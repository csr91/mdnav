//! `:@kp` studio: a read-only browser for a KeePass (`.kdbx`) database.
//!
//! Rules this module keeps:
//! - The file is opened read-only and never written back.
//! - The master password lives only in the unlock prompt, in a buffer that
//!   is wiped when dropped. It is never stored in the config or on disk.
//! - Passwords and other protected fields are masked unless the user asks
//!   to see the selected entry, and never reach the preview or `mdnav share`.
//! - Text is copied from the detail by mdnav itself (`y`, `Shift+Y`), so
//!   only values travel: no borders, labels or padding. A hidden value is
//!   never copied that way.
//! - A copied password is removed from the clipboard after
//!   [`CLIPBOARD_CLEAR_AFTER`], but only if the clipboard still holds it.
//! - The database is dropped when the studio locks: on `Shift+L`, on close
//!   and after [`AUTO_LOCK_AFTER`] without a key press.
//!
//! Wiping is best effort: entry titles, user names and a revealed password
//! pass through ordinary strings on their way to the screen.

use std::{
    cell::Cell,
    collections::HashSet,
    fs::File,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use keepass::{
    db::{fields, Entry, EntryId, GroupId},
    error::{CryptographyError, DatabaseKeyError, DatabaseOpenError},
    Database, DatabaseKey,
};
use zeroize::{Zeroize, Zeroizing};

/// How long a copied password stays in the clipboard.
pub const CLIPBOARD_CLEAR_AFTER: Duration = Duration::from_secs(15);
/// The studio locks itself after this long without a key press.
pub const AUTO_LOCK_AFTER: Duration = Duration::from_secs(300);
/// Longest master password the prompt accepts, in characters.
const MAX_PASSWORD_CHARS: usize = 256;
/// Deeper nesting than this is treated as a malformed file and not walked.
const MAX_GROUP_DEPTH: usize = 64;
/// Tree width step used until the user picks one with `Shift+1..5`.
const DEFAULT_SPLIT_LEVEL: u8 = 4;
/// What a hidden value looks like. Fixed width, so it does not leak the length.
pub const MASK: &str = "••••••••";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KpRowKind {
    Group { id: GroupId, expanded: bool },
    Entry { id: EntryId },
}

/// One line of the left panel: a group or an entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KpRow {
    pub depth: usize,
    pub label: String,
    /// Dimmed text after the label: the entry count of a group, the user
    /// name of an entry, or the group path of a search result.
    pub hint: String,
    pub kind: KpRowKind,
}

/// One line of the right panel. `value` is already masked when it has to be.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KpDetailLine {
    pub label: String,
    pub value: String,
    pub secret: bool,
    /// False while `value` is a stand-in for something hidden or empty.
    copyable: bool,
}

/// One screen row of the right panel: a [`KpDetailLine`], or a piece of one
/// that did not fit the panel width.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KpDetailRow {
    /// Empty on the continuation rows of a wrapped line.
    pub label: String,
    pub text: String,
    pub secret: bool,
    /// Index of the line this row belongs to.
    pub line: usize,
    copyable: bool,
}

/// `Shift+Y` in the detail: a character cursor, as in the file preview.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct KpSelection {
    /// Where the selection starts, once `y` marked it.
    anchor: Option<(usize, usize)>,
    /// Column to return to after crossing a shorter row.
    preferred_column: usize,
}

/// Which panel takes the movement keys, as in the file browser.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum KpFocus {
    #[default]
    Tree,
    Detail,
}

/// What a key press did, for the caller to reflect in the status bar.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KpOutcome {
    Stay,
    Status(String),
    Closed,
}

/// The master-password prompt shown while the database is locked.
pub struct KpUnlock {
    input: Zeroizing<String>,
    pub error: Option<String>,
}

impl KpUnlock {
    fn new(error: Option<String>) -> Self {
        Self {
            // Room for the longest password up front: a buffer that never
            // reallocates leaves no stray copies of what was typed.
            input: Zeroizing::new(String::with_capacity(MAX_PASSWORD_CHARS * 4)),
            error,
        }
    }

    /// How many characters were typed, to draw that many dots.
    pub fn typed_chars(&self) -> usize {
        self.input.chars().count()
    }
}

/// A decrypt running on a worker thread. Key derivation can take a second
/// or two, so it must not freeze the screen.
pub struct KpOpening {
    rx: Receiver<Result<Database, String>>,
    pub started: Instant,
}

struct PendingClear {
    secret: Zeroizing<String>,
    clear_at: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CopyField {
    Password,
    Username,
    Url,
}

#[derive(Default)]
pub struct KpStudio {
    pub active: bool,
    pub path: Option<PathBuf>,
    pub unlock: Option<KpUnlock>,
    pub opening: Option<KpOpening>,
    db: Option<Database>,
    rows: Vec<KpRow>,
    collapsed: HashSet<GroupId>,
    pub cursor: usize,
    pub filter: String,
    pub filtering: bool,
    /// Show the protected values of the selected entry. Reset on every move.
    pub reveal: bool,
    /// Row and column of the cursor in the detail panel.
    detail_cursor: usize,
    detail_column: usize,
    /// First detail row on screen.
    detail_scroll: usize,
    selection: Option<KpSelection>,
    /// Width and height the detail panel was last drawn at. Wrapping and
    /// scrolling depend on them, and only the renderer knows them.
    detail_view: Cell<(u16, u16)>,
    pub focus: KpFocus,
    /// Show only the focused panel (`Shift+0`). It follows the focus.
    pub fullscreen: bool,
    /// Width of the tree panel, 1 to 5 (`Shift+1..5`). 0 means not chosen.
    split_level: u8,
    clipboard: Option<PendingClear>,
    last_activity: Option<Instant>,
}

impl KpStudio {
    /// Opens the studio on `path`, locked: the next thing shown is the
    /// master-password prompt.
    pub fn open(&mut self, path: &Path) {
        self.forget();
        self.active = true;
        self.path = Some(path.to_path_buf());
        self.unlock = Some(KpUnlock::new(None));
        self.last_activity = Some(Instant::now());
    }

    /// Leaves the studio and drops the decrypted database. A password that
    /// was just copied keeps its countdown, so it can still be pasted.
    pub fn close(&mut self) {
        self.forget();
        self.active = false;
        self.path = None;
    }

    /// Drops the decrypted database and asks for the master password again.
    pub fn lock(&mut self) {
        self.forget();
        if self.active {
            self.unlock = Some(KpUnlock::new(None));
        }
    }

    /// Called when mdnav exits: nothing can clear the clipboard later, so a
    /// password still waiting there is removed now.
    pub fn shutdown(&mut self) {
        self.forget();
        self.clear_clipboard_now();
    }

    fn forget(&mut self) {
        self.db = None;
        self.rows.clear();
        self.collapsed.clear();
        self.cursor = 0;
        self.filter.clear();
        self.filtering = false;
        self.reveal = false;
        self.reset_detail();
        self.focus = KpFocus::Tree;
        self.opening = None;
        self.unlock = None;
    }

    /// The tree width step, with the same meaning as in the file browser.
    pub fn split_level(&self) -> u8 {
        if self.split_level == 0 {
            DEFAULT_SPLIT_LEVEL
        } else {
            self.split_level
        }
    }

    pub fn is_unlocked(&self) -> bool {
        self.db.is_some()
    }

    /// True while something on screen changes without a key press.
    pub fn busy(&self) -> bool {
        self.opening.is_some()
    }

    pub fn rows(&self) -> &[KpRow] {
        &self.rows
    }

    pub fn file_name(&self) -> String {
        self.path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Seconds until a copied password leaves the clipboard, if one is there.
    pub fn clipboard_seconds_left(&self) -> Option<u64> {
        self.clipboard.as_ref().map(|pending| {
            pending
                .clear_at
                .saturating_duration_since(Instant::now())
                .as_secs()
                + 1
        })
    }

    /// Runs the timers. Returns a status line when one of them fired.
    pub fn poll(&mut self) -> Option<String> {
        self.poll_with(AUTO_LOCK_AFTER)
    }

    fn poll_with(&mut self, auto_lock_after: Duration) -> Option<String> {
        let mut status = None;

        let opened = self.opening.as_ref().map(|opening| opening.rx.try_recv());
        match opened {
            Some(Ok(Ok(db))) => {
                self.opening = None;
                let entries = self.finish_unlock(db);
                status = Some(format!("Base abierta: {entries} entradas"));
            }
            Some(Ok(Err(message))) => {
                self.opening = None;
                self.unlock = Some(KpUnlock::new(Some(message.clone())));
                status = Some(message);
            }
            Some(Err(TryRecvError::Disconnected)) => {
                let message = String::from("No se pudo abrir la base");
                self.opening = None;
                self.unlock = Some(KpUnlock::new(Some(message.clone())));
                status = Some(message);
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }

        let clear_due = self
            .clipboard
            .as_ref()
            .is_some_and(|pending| Instant::now() >= pending.clear_at);
        if clear_due && self.clear_clipboard_now() {
            status = Some(String::from("Clave borrada del portapapeles"));
        }

        let idle = self
            .last_activity
            .is_some_and(|last| last.elapsed() >= auto_lock_after);
        if self.active && self.db.is_some() && idle {
            self.lock();
            status = Some(String::from("KeePass bloqueado por inactividad"));
        }
        // A master password left half typed is not kept around either.
        if let Some(unlock) = self.unlock.as_mut().filter(|_| idle) {
            if unlock.typed_chars() > 0 {
                unlock.input.zeroize();
                status = Some(String::from("Clave sin enviar borrada por inactividad"));
            }
        }

        status
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> KpOutcome {
        self.last_activity = Some(Instant::now());
        if self.opening.is_some() {
            // Decrypting: nothing to act on yet, except giving up.
            if key.code == KeyCode::Esc {
                self.opening = None;
                self.unlock = Some(KpUnlock::new(None));
                return KpOutcome::Status(String::from("Apertura cancelada"));
            }
            return KpOutcome::Stay;
        }
        if self.unlock.is_some() {
            return self.handle_unlock_key(key);
        }
        if self.filtering {
            return self.handle_filter_key(key);
        }
        if self.selection.is_some() {
            return self.handle_selection_key(key);
        }
        self.handle_browse_key(key)
    }

    fn handle_unlock_key(&mut self, key: KeyEvent) -> KpOutcome {
        let Some(unlock) = self.unlock.as_mut() else {
            return KpOutcome::Stay;
        };
        let chord = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                self.close();
                KpOutcome::Closed
            }
            KeyCode::Enter => self.start_opening(),
            KeyCode::Backspace => {
                unlock.input.pop();
                unlock.error = None;
                KpOutcome::Stay
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                unlock.input.zeroize();
                unlock.error = None;
                KpOutcome::Stay
            }
            KeyCode::Char(c) if !chord => {
                if unlock.typed_chars() < MAX_PASSWORD_CHARS {
                    unlock.input.push(c);
                }
                unlock.error = None;
                KpOutcome::Stay
            }
            _ => KpOutcome::Stay,
        }
    }

    fn start_opening(&mut self) -> KpOutcome {
        let Some(path) = self.path.clone() else {
            return KpOutcome::Stay;
        };
        let Some(unlock) = self.unlock.take() else {
            return KpOutcome::Stay;
        };
        if unlock.input.is_empty() {
            let message = String::from("La clave esta vacia");
            self.unlock = Some(KpUnlock::new(Some(message.clone())));
            return KpOutcome::Status(message);
        }
        let password = unlock.input;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            // The receiver is gone if the user cancelled: nothing to report.
            let _ = tx.send(open_database(&path, &password));
        });
        self.opening = Some(KpOpening {
            rx,
            started: Instant::now(),
        });
        KpOutcome::Status(String::from("Abriendo la base..."))
    }

    /// Takes the decrypted database and builds the tree. Returns how many
    /// entries it holds.
    fn finish_unlock(&mut self, db: Database) -> usize {
        let entries = db.num_entries();
        self.collapsed.clear();
        if let Some(bin) = db.recycle_bin() {
            self.collapsed.insert(bin.id());
        }
        self.db = Some(db);
        self.cursor = 0;
        self.rebuild_rows();
        entries
    }

    fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        if let Some(db) = self.db.as_ref() {
            let bin = db.recycle_bin().map(|group| group.id());
            let needle = self.filter.trim().to_lowercase();
            if needle.is_empty() {
                push_children(db, db.root().id(), 0, &self.collapsed, bin, &mut rows);
            } else {
                let mut trail = Vec::new();
                collect_matches(db, db.root().id(), &mut trail, bin, &needle, &mut rows);
            }
        }
        self.rows = rows;
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        self.reveal = false;
        self.reset_detail();
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> KpOutcome {
        let chord = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                self.filtering = false;
                self.filter.clear();
                self.cursor = 0;
                self.rebuild_rows();
                KpOutcome::Status(String::from("Busqueda limpiada"))
            }
            KeyCode::Enter => {
                self.filtering = false;
                KpOutcome::Status(format!("{} resultados", self.rows.len()))
            }
            KeyCode::Down => self.move_cursor(1),
            KeyCode::Up => self.move_cursor(-1),
            KeyCode::Backspace => {
                self.filter.pop();
                self.cursor = 0;
                self.rebuild_rows();
                KpOutcome::Stay
            }
            KeyCode::Char(c) if !chord => {
                self.filter.push(c);
                self.cursor = 0;
                self.rebuild_rows();
                KpOutcome::Stay
            }
            _ => KpOutcome::Stay,
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent) -> KpOutcome {
        match key.code {
            KeyCode::Esc => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.cursor = 0;
                    self.rebuild_rows();
                    return KpOutcome::Status(String::from("Busqueda limpiada"));
                }
                self.close();
                KpOutcome::Closed
            }
            KeyCode::Tab | KeyCode::BackTab => self.toggle_focus(),
            KeyCode::Char(')') => self.toggle_fullscreen(),
            KeyCode::Char('!') => self.set_split_level(1),
            KeyCode::Char('@') => self.set_split_level(2),
            KeyCode::Char('#') => self.set_split_level(3),
            KeyCode::Char('$') => self.set_split_level(4),
            KeyCode::Char('%') => self.set_split_level(5),
            KeyCode::PageDown => self.page_detail(5),
            KeyCode::PageUp => self.page_detail(-5),
            KeyCode::Char('Y') => self.start_selection(),
            KeyCode::Char('/') => {
                self.focus = KpFocus::Tree;
                self.filtering = true;
                KpOutcome::Status(String::from("Buscar: escribi y Enter"))
            }
            KeyCode::Char('p') => self.copy_field(CopyField::Password),
            KeyCode::Char('u') => self.copy_field(CopyField::Username),
            KeyCode::Char('w') => self.copy_field(CopyField::Url),
            KeyCode::Char('v') => self.toggle_reveal(),
            KeyCode::Char('L') => {
                self.lock();
                KpOutcome::Status(String::from("KeePass bloqueado"))
            }
            _ => match self.focus {
                KpFocus::Tree => self.handle_tree_key(key),
                KpFocus::Detail => self.handle_detail_key(key),
            },
        }
    }

    /// Movement while the tree has the focus.
    fn handle_tree_key(&mut self, key: KeyEvent) -> KpOutcome {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_cursor(-1),
            KeyCode::Home => self.move_cursor(isize::MIN),
            KeyCode::End => self.move_cursor(isize::MAX),
            KeyCode::Enter => self.activate_row(),
            KeyCode::Char('l') | KeyCode::Right => self.set_expanded(true),
            KeyCode::Char('h') | KeyCode::Left => self.collapse_or_parent(),
            _ => KpOutcome::Stay,
        }
    }

    /// Movement while the detail has the focus: the same keys move a row
    /// cursor there and the selected entry stays put.
    fn handle_detail_key(&mut self, key: KeyEvent) -> KpOutcome {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.move_detail_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_detail_cursor(-1),
            KeyCode::Home => self.move_detail_cursor(isize::MIN),
            KeyCode::End => self.move_detail_cursor(isize::MAX),
            KeyCode::Char('y') | KeyCode::Enter => self.copy_detail_line(),
            _ => KpOutcome::Stay,
        }
    }

    /// Selection mode: the keys of the file preview's `Shift+Y`.
    fn handle_selection_key(&mut self, key: KeyEvent) -> KpOutcome {
        match key.code {
            KeyCode::Esc | KeyCode::Char('Y') => {
                self.selection = None;
                self.detail_column = 0;
                KpOutcome::Status(String::from("Seleccion cerrada"))
            }
            KeyCode::Char('y') => self.mark_or_copy_selection(),
            KeyCode::Char('h') | KeyCode::Left => self.move_detail_column(-1),
            KeyCode::Char('l') | KeyCode::Right => self.move_detail_column(1),
            KeyCode::Char('j') | KeyCode::Down => self.move_detail_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_detail_cursor(-1),
            KeyCode::Home => self.move_detail_column(isize::MIN),
            KeyCode::End => self.move_detail_column(isize::MAX),
            _ => KpOutcome::Stay,
        }
    }

    fn reset_detail(&mut self) {
        self.detail_cursor = 0;
        self.detail_column = 0;
        self.detail_scroll = 0;
        self.selection = None;
    }

    /// Rows the detail panel shows at once. Unknown until the first draw:
    /// then nothing needs to scroll.
    fn view_height(&self) -> usize {
        match self.detail_view.get().1 {
            0 => usize::MAX,
            height => usize::from(height),
        }
    }

    fn row_len(&self, rows: &[KpDetailRow]) -> usize {
        rows.get(self.detail_cursor)
            .map_or(0, |row| row.text.chars().count())
    }

    fn move_detail_cursor(&mut self, delta: isize) -> KpOutcome {
        let rows = self.detail_rows();
        let last = rows.len().saturating_sub(1);
        self.detail_cursor = self.detail_cursor.saturating_add_signed(delta).min(last);
        let preferred = self
            .selection
            .map_or(0, |selection| selection.preferred_column);
        self.detail_column = preferred.min(self.row_len(&rows));

        let height = self.view_height();
        if self.detail_cursor < self.detail_scroll {
            self.detail_scroll = self.detail_cursor;
        } else if self.detail_cursor - self.detail_scroll >= height {
            self.detail_scroll = self.detail_cursor + 1 - height;
        }
        KpOutcome::Stay
    }

    fn move_detail_column(&mut self, delta: isize) -> KpOutcome {
        let len = self.row_len(&self.detail_rows());
        self.detail_column = self.detail_column.saturating_add_signed(delta).min(len);
        if let Some(selection) = self.selection.as_mut() {
            selection.preferred_column = self.detail_column;
        }
        KpOutcome::Stay
    }

    /// `PageDown` / `PageUp`. With the detail focused the cursor jumps; from
    /// the tree the panel scrolls and the cursor is kept inside the view.
    fn page_detail(&mut self, delta: isize) -> KpOutcome {
        if self.focus == KpFocus::Detail {
            return self.move_detail_cursor(delta);
        }
        let rows = self.detail_rows().len();
        let height = self.view_height();
        let top = rows.saturating_sub(height.min(rows));
        self.detail_scroll = self.detail_scroll.saturating_add_signed(delta).min(top);
        let bottom = self
            .detail_scroll
            .saturating_add(height - 1)
            .min(rows.saturating_sub(1));
        self.detail_cursor = self.detail_cursor.clamp(self.detail_scroll, bottom);
        self.detail_column = 0;
        KpOutcome::Stay
    }

    fn start_selection(&mut self) -> KpOutcome {
        if self.detail_rows().is_empty() {
            return KpOutcome::Status(String::from("No hay contenido para seleccionar"));
        }
        self.focus = KpFocus::Detail;
        self.selection = Some(KpSelection::default());
        self.detail_column = 0;
        KpOutcome::Status(String::from(
            "Seleccion: y marca el inicio, mover extiende, y copia",
        ))
    }

    fn mark_or_copy_selection(&mut self) -> KpOutcome {
        let position = (self.detail_cursor, self.detail_column);
        match self.selection.as_mut() {
            Some(selection) if selection.anchor.is_none() => {
                selection.anchor = Some(position);
                return KpOutcome::Status(String::from(
                    "Seleccion marcada: mover extiende, y copia",
                ));
            }
            Some(_) => {}
            None => return KpOutcome::Stay,
        }
        let picked = self.selected_text();
        if let Some(selection) = self.selection.as_mut() {
            selection.anchor = None;
        }
        match picked {
            Some((text, secret)) => self.copy_text(text, secret, "seleccion"),
            None => KpOutcome::Status(String::from("No hay texto para copiar")),
        }
    }

    /// The selected text: values only. Pieces of a wrapped line are joined
    /// back together, separate lines get a line break, and rows that show a
    /// stand-in for a hidden value contribute nothing. The flag tells
    /// whether a protected value is part of it.
    fn selected_text(&self) -> Option<(Zeroizing<String>, bool)> {
        let (start, end) = self.selection_range()?;
        let rows = self.detail_rows();
        let mut text = Zeroizing::new(String::new());
        let mut secret = false;
        let mut previous_line = None;
        for (index, row) in rows.iter().enumerate().take(end.0 + 1).skip(start.0) {
            if !row.copyable {
                continue;
            }
            let chars: Vec<char> = row.text.chars().collect();
            let from = if index == start.0 {
                start.1.min(chars.len())
            } else {
                0
            };
            let to = if index == end.0 {
                end.1.min(chars.len())
            } else {
                chars.len()
            };
            if previous_line.is_some_and(|line| line != row.line) {
                text.push('\n');
            }
            text.extend(&chars[from..to]);
            previous_line = Some(row.line);
            secret |= row.secret;
        }
        (!text.is_empty()).then_some((text, secret))
    }

    /// The whole value of the line under the detail cursor, wrapped or not.
    fn detail_line_text(&self) -> Result<(Zeroizing<String>, bool), &'static str> {
        let rows = self.detail_rows();
        let Some(current) = rows.get(self.detail_cursor) else {
            return Err("No hay nada para copiar");
        };
        if !current.copyable {
            return Err("Campo oculto: v lo muestra, p copia la clave");
        }
        let text: String = rows
            .iter()
            .filter(|row| row.line == current.line)
            .map(|row| row.text.as_str())
            .collect();
        if text.is_empty() {
            return Err("El campo esta vacio");
        }
        Ok((Zeroizing::new(text), current.secret))
    }

    fn copy_detail_line(&mut self) -> KpOutcome {
        match self.detail_line_text() {
            Ok((text, secret)) => self.copy_text(text, secret, "campo"),
            Err(reason) => KpOutcome::Status(String::from(reason)),
        }
    }

    /// Puts `value` on the clipboard. A protected value gets the same
    /// treatment as the password: flagged sensitive and cleared on a timer.
    fn copy_text(&mut self, value: Zeroizing<String>, secret: bool, what: &str) -> KpOutcome {
        if !clipboard::set(&value, secret) {
            return KpOutcome::Status(String::from("No se pudo acceder al portapapeles"));
        }
        if secret {
            self.clipboard = Some(PendingClear {
                secret: value,
                clear_at: Instant::now() + CLIPBOARD_CLEAR_AFTER,
            });
            KpOutcome::Status(format!(
                "Copiado: {what}. Se borra del portapapeles en {} s",
                CLIPBOARD_CLEAR_AFTER.as_secs()
            ))
        } else {
            // The clipboard no longer holds a password: nothing to clear.
            self.clipboard = None;
            KpOutcome::Status(format!("Copiado: {what}"))
        }
    }

    fn toggle_focus(&mut self) -> KpOutcome {
        self.focus = match self.focus {
            KpFocus::Tree => KpFocus::Detail,
            KpFocus::Detail => KpFocus::Tree,
        };
        KpOutcome::Status(String::from(match self.focus {
            KpFocus::Tree => "Foco: arbol",
            KpFocus::Detail => "Foco: detalle",
        }))
    }

    fn toggle_fullscreen(&mut self) -> KpOutcome {
        self.fullscreen = !self.fullscreen;
        KpOutcome::Status(String::from(match (self.fullscreen, self.focus) {
            (false, _) => "Pantalla completa desactivada",
            (true, KpFocus::Tree) => "Pantalla completa: arbol",
            (true, KpFocus::Detail) => "Pantalla completa: detalle",
        }))
    }

    fn set_split_level(&mut self, level: u8) -> KpOutcome {
        self.split_level = level.clamp(1, 5);
        KpOutcome::Status(format!("Separacion ajustada: {}", self.split_level))
    }

    fn move_cursor(&mut self, delta: isize) -> KpOutcome {
        let last = self.rows.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
        self.reveal = false;
        self.reset_detail();
        KpOutcome::Stay
    }

    fn selected_group(&self) -> Option<(GroupId, bool)> {
        match self.rows.get(self.cursor)?.kind {
            KpRowKind::Group { id, expanded } => Some((id, expanded)),
            KpRowKind::Entry { .. } => None,
        }
    }

    fn selected_entry(&self) -> Option<EntryId> {
        match self.rows.get(self.cursor)?.kind {
            KpRowKind::Entry { id } => Some(id),
            KpRowKind::Group { .. } => None,
        }
    }

    fn activate_row(&mut self) -> KpOutcome {
        match self.selected_group() {
            Some((_, expanded)) => self.set_expanded(!expanded),
            None if self.selected_entry().is_some() => KpOutcome::Status(String::from(
                "p copia la clave · u el usuario · w la URL · v la muestra",
            )),
            None => KpOutcome::Stay,
        }
    }

    fn set_expanded(&mut self, expanded: bool) -> KpOutcome {
        let Some((id, _)) = self.selected_group() else {
            return KpOutcome::Stay;
        };
        if expanded {
            self.collapsed.remove(&id);
        } else {
            self.collapsed.insert(id);
        }
        self.rebuild_rows();
        KpOutcome::Stay
    }

    /// `h`: folds an open group; anywhere else jumps to the enclosing group.
    fn collapse_or_parent(&mut self) -> KpOutcome {
        if let Some((_, true)) = self.selected_group() {
            return self.set_expanded(false);
        }
        let Some(depth) = self.rows.get(self.cursor).map(|row| row.depth) else {
            return KpOutcome::Stay;
        };
        if depth == 0 {
            return KpOutcome::Stay;
        }
        let parent = self.rows[..self.cursor]
            .iter()
            .rposition(|row| row.depth + 1 == depth && matches!(row.kind, KpRowKind::Group { .. }));
        if let Some(index) = parent {
            self.cursor = index;
            self.reveal = false;
            self.reset_detail();
        }
        KpOutcome::Stay
    }

    fn toggle_reveal(&mut self) -> KpOutcome {
        if self.selected_entry().is_none() {
            return KpOutcome::Status(String::from("Elegi una entrada"));
        }
        self.reveal = !self.reveal;
        // Hidden and shown values wrap differently: keep the cursor on a row.
        self.selection = None;
        self.move_detail_cursor(0);
        KpOutcome::Status(String::from(if self.reveal {
            "Clave visible. v la oculta"
        } else {
            "Clave oculta"
        }))
    }

    fn copy_field(&mut self, field: CopyField) -> KpOutcome {
        let Some(id) = self.selected_entry() else {
            return KpOutcome::Status(String::from("Elegi una entrada"));
        };
        let (key, name) = match field {
            CopyField::Password => (fields::PASSWORD, "clave"),
            CopyField::Username => (fields::USERNAME, "usuario"),
            CopyField::Url => (fields::URL, "URL"),
        };
        let value = self
            .db
            .as_ref()
            .and_then(|db| db.entry(id))
            .and_then(|entry| entry.get(key).map(|text| Zeroizing::new(text.to_string())));
        let Some(value) = value.filter(|text| !text.is_empty()) else {
            return KpOutcome::Status(format!("La entrada no tiene {name}"));
        };
        self.copy_text(value, field == CopyField::Password, name)
    }

    /// Empties the clipboard if it still holds the password this studio put
    /// there. Anything the user copied afterwards is left alone.
    fn clear_clipboard_now(&mut self) -> bool {
        let Some(pending) = self.clipboard.take() else {
            return false;
        };
        let still_ours =
            clipboard::get().is_some_and(|current| current.as_str() == pending.secret.as_str());
        if still_ours {
            clipboard::clear();
        }
        still_ours
    }

    /// Called by the renderer with the inner size of the detail panel.
    pub fn set_detail_view(&self, width: u16, height: u16) {
        self.detail_view.set((width, height));
    }

    /// Width of the label column of the detail panel.
    pub fn detail_label_width(&self) -> usize {
        label_width(&self.detail())
    }

    /// The detail panel as screen rows: every line wrapped to the width the
    /// panel was last drawn at.
    pub fn detail_rows(&self) -> Vec<KpDetailRow> {
        let lines = self.detail();
        let width = usize::from(self.detail_view.get().0);
        let room = width.saturating_sub(label_width(&lines) + 2);
        // Not drawn yet, or too narrow to wrap sensibly: leave lines whole.
        let wrap = if room == 0 { usize::MAX } else { room };

        let mut rows = Vec::new();
        for (index, line) in lines.into_iter().enumerate() {
            let chars: Vec<char> = line.value.chars().collect();
            let mut pieces: Vec<String> = chars
                .chunks(wrap)
                .map(|piece| piece.iter().collect())
                .collect();
            if pieces.is_empty() {
                pieces.push(String::new());
            }
            for (piece, text) in pieces.into_iter().enumerate() {
                rows.push(KpDetailRow {
                    label: if piece == 0 {
                        line.label.clone()
                    } else {
                        String::new()
                    },
                    text,
                    secret: line.secret,
                    line: index,
                    copyable: line.copyable,
                });
            }
        }
        rows
    }

    /// Row and column of the detail cursor.
    pub fn detail_position(&self) -> (usize, usize) {
        (self.detail_cursor, self.detail_column)
    }

    /// First detail row on screen.
    pub fn detail_top(&self) -> usize {
        self.detail_scroll
    }

    pub fn selecting(&self) -> bool {
        self.selection.is_some()
    }

    /// Start and end (row, column) of the marked selection, in order.
    pub fn selection_range(&self) -> Option<((usize, usize), (usize, usize))> {
        let anchor = self.selection?.anchor?;
        let cursor = (self.detail_cursor, self.detail_column);
        Some(if anchor <= cursor {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        })
    }

    /// The right panel for the selected row.
    pub fn detail(&self) -> Vec<KpDetailLine> {
        let Some(db) = self.db.as_ref() else {
            return Vec::new();
        };
        let Some(row) = self.rows.get(self.cursor) else {
            return Vec::new();
        };
        match row.kind {
            KpRowKind::Group { id, .. } => {
                let Some(group) = db.group(id) else {
                    return Vec::new();
                };
                let mut lines = vec![
                    plain_line("Grupo", &group.name),
                    plain_line("Entradas", &count_entries(db, id, 0).to_string()),
                ];
                push_multiline(&mut lines, "Notas", group.notes.as_deref().unwrap_or(""));
                lines
            }
            KpRowKind::Entry { id } => match db.entry(id) {
                Some(entry) => entry_detail(&entry, self.reveal),
                None => Vec::new(),
            },
        }
    }

    pub fn footer(&self) -> String {
        if self.opening.is_some() {
            return String::from("KEEPASS  Abriendo la base... · Esc cancela");
        }
        if self.unlock.is_some() {
            return String::from("KEEPASS  Enter abre · Ctrl+U borra lo escrito · Esc cierra");
        }
        if self.filtering {
            return format!(
                "KEEPASS  Buscar: {}█ · ↑↓ mover · Enter fija · Esc limpia",
                self.filter
            );
        }
        let countdown = self
            .clipboard_seconds_left()
            .map(|seconds| format!("clave en portapapeles {seconds} s · "))
            .unwrap_or_default();
        if self.selection.is_some() {
            return format!(
                "KEEPASS  {countdown}SELECCION  h/j/k/l mover · y marca el inicio, y de nuevo copia · Esc sale"
            );
        }
        let movement = match self.focus {
            KpFocus::Tree => "j/k mover · Enter grupo",
            KpFocus::Detail => "j/k mover · y copia el campo · Shift+Y seleccionar",
        };
        format!(
            "KEEPASS  {countdown}{movement} · Tab panel · / buscar · p clave · u usuario · w URL · v ver · Shift+L bloquear · Esc"
        )
    }
}

fn open_database(path: &Path, password: &str) -> Result<Database, String> {
    let mut file =
        File::open(path).map_err(|err| format!("No se pudo leer {}: {err}", path.display()))?;
    Database::open(&mut file, DatabaseKey::new().with_password(password)).map_err(|err| match err {
        // KDBX 4 detects a wrong key up front. KDBX 3 only finds out when the
        // payload decrypts to garbage, which usually surfaces as bad padding.
        DatabaseOpenError::Key(DatabaseKeyError::IncorrectKey)
        | DatabaseOpenError::Cryptography(CryptographyError::InvalidPadding(_)) => {
            String::from("Clave incorrecta, o la base necesita un archivo de clave")
        }
        other => format!("No se pudo abrir la base: {other}"),
    })
}

fn display_name(name: &str) -> String {
    if name.trim().is_empty() {
        String::from("(sin nombre)")
    } else {
        name.to_string()
    }
}

fn entry_title(entry: &Entry) -> String {
    display_name(entry.get_title().unwrap_or(""))
}

fn count_entries(db: &Database, group_id: GroupId, depth: usize) -> usize {
    if depth > MAX_GROUP_DEPTH {
        return 0;
    }
    let Some(group) = db.group(group_id) else {
        return 0;
    };
    let own = group.entry_ids().count();
    let children: Vec<GroupId> = group.group_ids().collect();
    own + children
        .into_iter()
        .map(|child| count_entries(db, child, depth + 1))
        .sum::<usize>()
}

/// Appends the groups, then the entries, of `group_id` at `depth`.
fn push_children(
    db: &Database,
    group_id: GroupId,
    depth: usize,
    collapsed: &HashSet<GroupId>,
    bin: Option<GroupId>,
    rows: &mut Vec<KpRow>,
) {
    if depth > MAX_GROUP_DEPTH {
        return;
    }
    let Some(group) = db.group(group_id) else {
        return;
    };
    let group_ids: Vec<GroupId> = group.group_ids().collect();
    let entry_ids: Vec<EntryId> = group.entry_ids().collect();

    for id in group_ids {
        let Some(child) = db.group(id) else {
            continue;
        };
        let expanded = !collapsed.contains(&id);
        let name = display_name(&child.name);
        rows.push(KpRow {
            depth,
            label: if Some(id) == bin {
                format!("{name} (papelera)")
            } else {
                name
            },
            hint: count_entries(db, id, 0).to_string(),
            kind: KpRowKind::Group { id, expanded },
        });
        if expanded {
            push_children(db, id, depth + 1, collapsed, bin, rows);
        }
    }
    for id in entry_ids {
        if let Some(entry) = db.entry(id) {
            rows.push(KpRow {
                depth,
                label: entry_title(&entry),
                hint: entry.get_username().unwrap_or("").to_string(),
                kind: KpRowKind::Entry { id },
            });
        }
    }
}

/// Search results: every matching entry, flat, with its group path as hint.
/// The recycle bin is skipped.
fn collect_matches(
    db: &Database,
    group_id: GroupId,
    trail: &mut Vec<String>,
    bin: Option<GroupId>,
    needle: &str,
    rows: &mut Vec<KpRow>,
) {
    if trail.len() > MAX_GROUP_DEPTH || Some(group_id) == bin {
        return;
    }
    let Some(group) = db.group(group_id) else {
        return;
    };
    let group_ids: Vec<GroupId> = group.group_ids().collect();
    let entry_ids: Vec<EntryId> = group.entry_ids().collect();

    for id in entry_ids {
        let Some(entry) = db.entry(id) else {
            continue;
        };
        if entry_matches(&entry, needle) {
            rows.push(KpRow {
                depth: 0,
                label: entry_title(&entry),
                hint: trail.join(" / "),
                kind: KpRowKind::Entry { id },
            });
        }
    }
    for id in group_ids {
        let Some(child) = db.group(id) else {
            continue;
        };
        trail.push(display_name(&child.name));
        collect_matches(db, id, trail, bin, needle, rows);
        trail.pop();
    }
}

/// Matches on title, user name, URL, notes and tags. Protected values are
/// never searched, so typing cannot be used to probe a password.
fn entry_matches(entry: &Entry, needle: &str) -> bool {
    let in_fields = [fields::TITLE, fields::USERNAME, fields::URL, fields::NOTES]
        .iter()
        .filter_map(|key| entry.fields.get(*key))
        .filter(|value| !value.is_protected())
        .any(|value| value.get().to_lowercase().contains(needle));
    in_fields
        || entry
            .tags
            .iter()
            .any(|tag| tag.to_lowercase().contains(needle))
}

fn label_width(lines: &[KpDetailLine]) -> usize {
    lines
        .iter()
        .map(|line| line.label.chars().count())
        .max()
        .unwrap_or(0)
}

fn plain_line(label: &str, value: &str) -> KpDetailLine {
    KpDetailLine {
        label: label.to_string(),
        value: value.to_string(),
        secret: false,
        copyable: true,
    }
}

fn secret_line(label: &str, value: &str, reveal: bool) -> KpDetailLine {
    KpDetailLine {
        label: label.to_string(),
        value: if value.is_empty() {
            String::from("(vacia)")
        } else if reveal {
            value.to_string()
        } else {
            String::from(MASK)
        },
        secret: true,
        copyable: reveal && !value.is_empty(),
    }
}

/// Adds `text` one line per row; only the first row carries the label.
fn push_multiline(lines: &mut Vec<KpDetailLine>, label: &str, text: &str) {
    for (index, line) in text.lines().enumerate() {
        lines.push(plain_line(if index == 0 { label } else { "" }, line));
    }
}

fn entry_detail(entry: &Entry, reveal: bool) -> Vec<KpDetailLine> {
    let mut lines = vec![
        plain_line("Titulo", &entry_title(entry)),
        plain_line("Usuario", entry.get_username().unwrap_or("")),
        secret_line("Clave", entry.get_password().unwrap_or(""), reveal),
        plain_line("URL", entry.get_url().unwrap_or("")),
    ];
    if !entry.tags.is_empty() {
        lines.push(plain_line("Tags", &entry.tags.join(", ")));
    }
    if entry.fields.contains_key(fields::OTP) {
        lines.push(plain_line("TOTP", "configurado (no se muestra)"));
    }

    // Notes can be marked protected too; treat them like any other field.
    match entry.fields.get(fields::NOTES) {
        Some(notes) if notes.is_protected() => {
            if reveal {
                push_multiline(&mut lines, "Notas", notes.get());
            } else if !notes.get().is_empty() {
                lines.push(secret_line("Notas", notes.get(), false));
            }
        }
        Some(notes) => push_multiline(&mut lines, "Notas", notes.get()),
        None => {}
    }

    let mut custom: Vec<&String> = entry
        .fields
        .keys()
        .filter(|key| !fields::KNOWN_FIELDS.contains(&key.as_str()) && key.as_str() != fields::OTP)
        .collect();
    custom.sort();
    for key in custom {
        let Some(value) = entry.fields.get(key) else {
            continue;
        };
        if value.is_protected() {
            lines.push(secret_line(key, value.get(), reveal));
        } else {
            lines.push(plain_line(key, value.get()));
        }
    }
    lines
}

/// Clipboard access for secrets. On Wayland it goes through `wl-copy`, which
/// keeps serving the selection after mdnav moves on and can flag it as
/// sensitive for clipboard managers; elsewhere it falls back to `arboard`.
mod clipboard {
    use zeroize::Zeroizing;

    pub fn set(value: &str, sensitive: bool) -> bool {
        #[cfg(target_os = "linux")]
        if wayland::available() && wayland::copy(value, sensitive) {
            return true;
        }
        let _ = sensitive;
        crate::app::copy_to_clipboard(value).unwrap_or(false)
    }

    pub fn get() -> Option<Zeroizing<String>> {
        #[cfg(target_os = "linux")]
        if wayland::available() {
            if let Some(text) = wayland::paste() {
                return Some(text);
            }
        }
        let text = arboard::Clipboard::new().ok()?.get_text().ok()?;
        Some(Zeroizing::new(text))
    }

    pub fn clear() {
        #[cfg(target_os = "linux")]
        if wayland::available() && wayland::clear() {
            return;
        }
        if let Ok(mut clipboard) = arboard::Clipboard::new() {
            let _ = clipboard.clear();
        }
    }

    #[cfg(target_os = "linux")]
    mod wayland {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };

        use zeroize::Zeroizing;

        pub fn available() -> bool {
            std::env::var_os("WAYLAND_DISPLAY").is_some()
        }

        /// `--sensitive` is recent; older `wl-copy` rejects it, so retry bare.
        pub fn copy(value: &str, sensitive: bool) -> bool {
            (sensitive && run_copy(&["--sensitive"], value)) || run_copy(&[], value)
        }

        /// The value goes through stdin: an argument would be visible to
        /// every process on the machine.
        fn run_copy(args: &[&str], value: &str) -> bool {
            let Ok(mut child) = Command::new("wl-copy")
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                return false;
            };
            let wrote = child
                .stdin
                .take()
                .is_some_and(|mut stdin| stdin.write_all(value.as_bytes()).is_ok());
            let finished = child.wait().is_ok_and(|status| status.success());
            wrote && finished
        }

        pub fn paste() -> Option<Zeroizing<String>> {
            let output = Command::new("wl-paste")
                .arg("--no-newline")
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let bytes = Zeroizing::new(output.stdout);
            std::str::from_utf8(&bytes)
                .ok()
                .map(|text| Zeroizing::new(text.to_string()))
        }

        pub fn clear() -> bool {
            Command::new("wl-copy")
                .arg("--clear")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState};
    use keepass::config::KdfConfig;

    const MASTER: &str = "clave-de-prueba";

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    /// Trabajo/ (Servidor, Wiki) · Personal/ (Banco) · Suelta · Papelera/ (Vieja)
    fn sample_db() -> Database {
        let mut db = Database::new();
        let bin_id;
        {
            let mut root = db.root_mut();
            {
                let mut work = root.add_group();
                work.name = "Trabajo".into();
                {
                    let mut server = work.add_entry();
                    server.set_unprotected(fields::TITLE, "Servidor");
                    server.set_unprotected(fields::USERNAME, "admin");
                    server.set_protected(fields::PASSWORD, "s3creta-servidor");
                    server.set_unprotected(fields::URL, "https://interno.example");
                    server.set_unprotected(fields::NOTES, "linea uno\nlinea dos");
                    server.set_protected("PIN", "4321");
                    server.tags.push("produccion".into());
                }
                let mut wiki = work.add_entry();
                wiki.set_unprotected(fields::TITLE, "Wiki");
                wiki.set_unprotected(fields::USERNAME, "lector");
            }
            {
                let mut personal = root.add_group();
                personal.name = "Personal".into();
                let mut bank = personal.add_entry();
                bank.set_unprotected(fields::TITLE, "Banco");
                bank.set_protected(fields::PASSWORD, "servidor-no-debe-encontrarse");
            }
            {
                let mut bin = root.add_group();
                bin.name = "Papelera".into();
                bin_id = bin.id();
                let mut old = bin.add_entry();
                old.set_unprotected(fields::TITLE, "Vieja servidor");
            }
            let mut loose = root.add_entry();
            loose.set_unprotected(fields::TITLE, "Suelta");
        }
        db.meta.recyclebin_uuid = Some(bin_id.uuid());
        db
    }

    fn unlocked() -> KpStudio {
        let mut studio = KpStudio::default();
        studio.open(Path::new("prueba.kdbx"));
        studio.unlock = None;
        studio.finish_unlock(sample_db());
        studio
    }

    fn labels(studio: &KpStudio) -> Vec<String> {
        studio
            .rows()
            .iter()
            .map(|row| format!("{}{}", "  ".repeat(row.depth), row.label))
            .collect()
    }

    fn select(studio: &mut KpStudio, label: &str) {
        studio.cursor = studio
            .rows()
            .iter()
            .position(|row| row.label == label)
            .unwrap_or_else(|| panic!("no hay fila {label}"));
    }

    fn value_of(studio: &KpStudio, label: &str) -> Option<String> {
        studio
            .detail()
            .into_iter()
            .find(|line| line.label == label)
            .map(|line| line.value)
    }

    #[test]
    fn tree_lists_groups_then_entries_and_folds_the_recycle_bin() {
        let studio = unlocked();
        assert_eq!(
            labels(&studio),
            [
                "Trabajo",
                "  Servidor",
                "  Wiki",
                "Personal",
                "  Banco",
                "Papelera (papelera)",
                "Suelta",
            ]
        );
        assert_eq!(studio.rows()[0].hint, "2");
        assert_eq!(studio.rows()[1].hint, "admin");
    }

    #[test]
    fn enter_folds_and_unfolds_a_group() {
        let mut studio = unlocked();
        select(&mut studio, "Trabajo");
        studio.handle_key(key(KeyCode::Enter));
        assert_eq!(labels(&studio)[..2], ["Trabajo", "Personal"]);
        studio.handle_key(key(KeyCode::Enter));
        assert_eq!(labels(&studio)[..2], ["Trabajo", "  Servidor"]);
    }

    #[test]
    fn h_jumps_from_an_entry_to_its_group() {
        let mut studio = unlocked();
        select(&mut studio, "Wiki");
        studio.handle_key(key(KeyCode::Char('h')));
        assert_eq!(studio.rows()[studio.cursor].label, "Trabajo");
    }

    #[test]
    fn password_is_masked_until_revealed_and_hides_again_on_move() {
        let mut studio = unlocked();
        select(&mut studio, "Servidor");
        assert_eq!(value_of(&studio, "Clave").as_deref(), Some(MASK));
        assert_eq!(value_of(&studio, "PIN").as_deref(), Some(MASK));
        assert_eq!(value_of(&studio, "Usuario").as_deref(), Some("admin"));

        studio.handle_key(key(KeyCode::Char('v')));
        assert_eq!(
            value_of(&studio, "Clave").as_deref(),
            Some("s3creta-servidor")
        );
        assert_eq!(value_of(&studio, "PIN").as_deref(), Some("4321"));

        studio.handle_key(key(KeyCode::Char('j')));
        assert!(!studio.reveal);
        studio.handle_key(key(KeyCode::Char('k')));
        assert_eq!(value_of(&studio, "Clave").as_deref(), Some(MASK));
    }

    #[test]
    fn masked_detail_never_contains_the_secret() {
        let mut studio = unlocked();
        select(&mut studio, "Servidor");
        let shown: String = studio.detail().into_iter().map(|line| line.value).collect();
        assert!(!shown.contains("s3creta"));
        assert!(!shown.contains("4321"));
    }

    #[test]
    fn notes_span_one_row_per_line() {
        let mut studio = unlocked();
        select(&mut studio, "Servidor");
        let notes: Vec<String> = studio
            .detail()
            .into_iter()
            .skip_while(|line| line.label != "Notas")
            .take(2)
            .map(|line| line.value)
            .collect();
        assert_eq!(notes, ["linea uno", "linea dos"]);
    }

    #[test]
    fn search_matches_visible_fields_but_not_passwords_or_the_bin() {
        let mut studio = unlocked();
        studio.handle_key(key(KeyCode::Char('/')));
        for c in "servidor".chars() {
            studio.handle_key(key(KeyCode::Char(c)));
        }
        // "Banco" has it in the password, "Vieja servidor" sits in the bin.
        assert_eq!(labels(&studio), ["Servidor"]);
        assert_eq!(studio.rows()[0].hint, "Trabajo");

        studio.handle_key(key(KeyCode::Esc));
        assert!(studio.filter.is_empty());
        assert_eq!(studio.rows().len(), 7);
    }

    #[test]
    fn search_finds_by_tag_and_by_user_name() {
        let mut studio = unlocked();
        studio.filter = String::from("PRODUCCION");
        studio.rebuild_rows();
        assert_eq!(labels(&studio), ["Servidor"]);
        studio.filter = String::from("lector");
        studio.rebuild_rows();
        assert_eq!(labels(&studio), ["Wiki"]);
    }

    #[test]
    fn tab_moves_the_focus_and_the_detail_takes_the_movement_keys() {
        let mut studio = unlocked();
        select(&mut studio, "Servidor");
        let cursor = studio.cursor;

        studio.handle_key(key(KeyCode::Tab));
        assert_eq!(studio.focus, KpFocus::Detail);
        studio.handle_key(key(KeyCode::Char('j')));
        assert_eq!(studio.cursor, cursor, "the selected entry stays put");
        assert_eq!(studio.detail_position(), (1, 0));
        studio.handle_key(key(KeyCode::End));
        assert_eq!(studio.detail_position().0, studio.detail().len() - 1);
        studio.handle_key(key(KeyCode::Char('j')));
        assert_eq!(studio.detail_position().0, studio.detail().len() - 1);
        studio.handle_key(key(KeyCode::Home));
        assert_eq!(studio.detail_position(), (0, 0));

        // Copy and reveal work from either panel.
        studio.handle_key(key(KeyCode::Char('v')));
        assert!(studio.reveal);

        studio.handle_key(key(KeyCode::Tab));
        assert_eq!(studio.focus, KpFocus::Tree);
        studio.handle_key(key(KeyCode::Char('j')));
        assert_eq!(studio.cursor, cursor + 1);
    }

    /// Servidor's detail, hidden: 0 Titulo · 1 Usuario · 2 Clave · 3 URL ·
    /// 4 Tags · 5-6 Notas · 7 PIN.
    fn on_server_detail() -> KpStudio {
        let mut studio = unlocked();
        select(&mut studio, "Servidor");
        studio.handle_key(key(KeyCode::Tab));
        studio
    }

    fn press(studio: &mut KpStudio, keys: &str) {
        for c in keys.chars() {
            studio.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn line_text(studio: &KpStudio) -> Result<(String, bool), &'static str> {
        studio
            .detail_line_text()
            .map(|(text, secret)| (text.to_string(), secret))
    }

    fn picked(studio: &KpStudio) -> Option<(String, bool)> {
        studio
            .selected_text()
            .map(|(text, secret)| (text.to_string(), secret))
    }

    #[test]
    fn y_takes_the_value_under_the_cursor_and_nothing_else() {
        let mut studio = on_server_detail();
        press(&mut studio, "j");
        assert_eq!(line_text(&studio), Ok((String::from("admin"), false)));
        press(&mut studio, "jj");
        assert_eq!(
            line_text(&studio),
            Ok((String::from("https://interno.example"), false))
        );
    }

    #[test]
    fn a_hidden_value_is_not_copied_until_it_is_shown() {
        let mut studio = on_server_detail();
        press(&mut studio, "jj");
        assert!(line_text(&studio).is_err(), "the password row is masked");

        press(&mut studio, "v");
        assert_eq!(
            line_text(&studio),
            Ok((String::from("s3creta-servidor"), true)),
            "shown, it copies and is flagged as a secret"
        );
    }

    #[test]
    fn a_wrapped_value_is_copied_whole() {
        let mut studio = on_server_detail();
        // "Usuario" is the widest label: 7 + 2 of gap + 10 for the value.
        studio.set_detail_view(19, 40);
        let url: Vec<String> = studio
            .detail_rows()
            .into_iter()
            .filter(|row| row.line == 3)
            .map(|row| format!("{}|{}", row.label, row.text))
            .collect();
        assert_eq!(url, ["URL|https://in", "|terno.exam", "|ple"]);

        press(&mut studio, "jjj");
        assert_eq!(
            line_text(&studio),
            Ok((String::from("https://interno.example"), false))
        );
        press(&mut studio, "j");
        assert_eq!(
            line_text(&studio),
            Ok((String::from("https://interno.example"), false)),
            "any piece of the wrapped line gives the whole value"
        );
    }

    #[test]
    fn selection_copies_values_only_and_skips_hidden_rows() {
        let mut studio = on_server_detail();
        press(&mut studio, "jY");
        assert!(studio.selecting());
        assert_eq!(picked(&studio), None, "nothing marked yet");

        // From the start of "admin", across the masked password, to "https".
        press(&mut studio, "yjjlllll");
        assert_eq!(studio.selection_range(), Some(((1, 0), (3, 5))));
        assert_eq!(picked(&studio), Some((String::from("admin\nhttps"), false)));
    }

    #[test]
    fn selection_keeps_line_breaks_but_not_wrapping() {
        let mut studio = on_server_detail();
        press(&mut studio, "jjjjjYy");
        studio.handle_key(key(KeyCode::Down));
        studio.handle_key(key(KeyCode::End));
        assert_eq!(
            picked(&studio),
            Some((String::from("linea uno\nlinea dos"), false))
        );

        // The same URL, now broken in three rows by a narrow panel.
        let mut studio = on_server_detail();
        studio.set_detail_view(19, 40);
        press(&mut studio, "jjjYlllllyjj");
        studio.handle_key(key(KeyCode::End));
        assert_eq!(
            picked(&studio),
            Some((String::from("://interno.example"), false))
        );
    }

    #[test]
    fn selecting_a_shown_password_flags_it_as_a_secret() {
        let mut studio = on_server_detail();
        press(&mut studio, "vjjYy");
        studio.handle_key(key(KeyCode::End));
        assert_eq!(
            picked(&studio),
            Some((String::from("s3creta-servidor"), true))
        );
    }

    #[test]
    fn selection_works_backwards_and_esc_leaves_it() {
        let mut studio = on_server_detail();
        press(&mut studio, "jYlllllyhhh");
        assert_eq!(picked(&studio), Some((String::from("min"), false)));

        studio.handle_key(key(KeyCode::Esc));
        assert!(!studio.selecting());
        assert!(studio.active, "Esc left the selection, not the studio");
        assert_eq!(studio.focus, KpFocus::Detail);
    }

    #[test]
    fn shift_y_from_the_tree_moves_to_the_detail() {
        let mut studio = unlocked();
        select(&mut studio, "Servidor");
        press(&mut studio, "Y");
        assert_eq!(studio.focus, KpFocus::Detail);
        assert!(studio.selecting());
    }

    #[test]
    fn the_detail_scrolls_to_keep_its_cursor_in_view() {
        let mut studio = on_server_detail();
        studio.set_detail_view(60, 3);
        press(&mut studio, "jjjj");
        assert_eq!(studio.detail_position().0, 4);
        assert_eq!(studio.detail_top(), 2);
        press(&mut studio, "kkkk");
        assert_eq!(studio.detail_top(), 0);

        // From the tree, PageDown scrolls and drags the cursor along.
        studio.handle_key(key(KeyCode::Tab));
        studio.handle_key(key(KeyCode::PageDown));
        assert_eq!(studio.detail_top(), 5);
        assert_eq!(studio.detail_position().0, 5);
    }

    #[test]
    fn moving_in_the_tree_resets_the_detail() {
        let mut studio = on_server_detail();
        press(&mut studio, "jjY");
        studio.handle_key(key(KeyCode::Esc));
        studio.handle_key(key(KeyCode::Tab));
        press(&mut studio, "j");
        assert_eq!(studio.detail_position(), (0, 0));
        assert!(!studio.selecting());
    }

    #[test]
    fn a_half_typed_password_is_wiped_when_idle() {
        let mut studio = KpStudio::default();
        studio.open(Path::new("prueba.kdbx"));
        press(&mut studio, "abc");
        assert_eq!(studio.poll(), None);
        assert_eq!(studio.unlock.as_ref().map(KpUnlock::typed_chars), Some(3));

        assert!(studio.poll_with(Duration::ZERO).is_some());
        assert_eq!(studio.unlock.as_ref().map(KpUnlock::typed_chars), Some(0));
    }

    #[test]
    fn search_from_the_detail_returns_the_focus_to_the_tree() {
        let mut studio = unlocked();
        studio.handle_key(key(KeyCode::Tab));
        studio.handle_key(key(KeyCode::Char('/')));
        assert_eq!(studio.focus, KpFocus::Tree);
        assert!(studio.filtering);
    }

    #[test]
    fn shift_digits_resize_the_panels_and_shift_zero_toggles_fullscreen() {
        let mut studio = unlocked();
        assert_eq!(studio.split_level(), DEFAULT_SPLIT_LEVEL);
        for (symbol, level) in [('!', 1), ('@', 2), ('#', 3), ('$', 4), ('%', 5)] {
            assert_eq!(
                studio.handle_key(key(KeyCode::Char(symbol))),
                KpOutcome::Status(format!("Separacion ajustada: {level}"))
            );
            assert_eq!(studio.split_level(), level);
        }

        studio.handle_key(key(KeyCode::Char(')')));
        assert!(studio.fullscreen);
        studio.handle_key(key(KeyCode::Tab));
        assert!(studio.fullscreen, "fullscreen follows the focus");
        assert_eq!(studio.focus, KpFocus::Detail);
        studio.handle_key(key(KeyCode::Char(')')));
        assert!(!studio.fullscreen);

        // The layout is a preference: locking does not reset it.
        studio.handle_key(key(KeyCode::Char('L')));
        assert_eq!(studio.split_level(), 5);
        assert_eq!(studio.focus, KpFocus::Tree);
    }

    #[test]
    fn lock_drops_the_database_and_asks_for_the_password_again() {
        let mut studio = unlocked();
        assert_eq!(
            studio.handle_key(key(KeyCode::Char('L'))),
            KpOutcome::Status(String::from("KeePass bloqueado"))
        );
        assert!(!studio.is_unlocked());
        assert!(studio.rows().is_empty());
        assert!(studio.detail().is_empty());
        assert!(studio.unlock.is_some());
        assert!(studio.active);
    }

    #[test]
    fn idle_studio_locks_itself() {
        let mut studio = unlocked();
        assert_eq!(studio.poll(), None);
        assert!(studio.is_unlocked());

        assert_eq!(
            studio.poll_with(Duration::ZERO).as_deref(),
            Some("KeePass bloqueado por inactividad")
        );
        assert!(!studio.is_unlocked());
        assert!(studio.unlock.is_some());
    }

    #[test]
    fn esc_closes_and_forgets_everything() {
        let mut studio = unlocked();
        assert_eq!(studio.handle_key(key(KeyCode::Esc)), KpOutcome::Closed);
        assert!(!studio.active);
        assert!(!studio.is_unlocked());
        assert!(studio.path.is_none());
    }

    #[test]
    fn prompt_edits_and_refuses_an_empty_password() {
        let mut studio = KpStudio::default();
        studio.open(Path::new("prueba.kdbx"));
        assert!(matches!(
            studio.handle_key(key(KeyCode::Enter)),
            KpOutcome::Status(_)
        ));
        assert!(studio.opening.is_none());

        for c in "abc".chars() {
            studio.handle_key(key(KeyCode::Char(c)));
        }
        studio.handle_key(key(KeyCode::Backspace));
        assert_eq!(studio.unlock.as_ref().map(KpUnlock::typed_chars), Some(2));

        let mut clear = key(KeyCode::Char('u'));
        clear.modifiers = KeyModifiers::CONTROL;
        studio.handle_key(clear);
        assert_eq!(studio.unlock.as_ref().map(KpUnlock::typed_chars), Some(0));
    }

    fn saved_copy(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("mdnav-kp-{}-{name}.kdbx", std::process::id()));
        let mut db = sample_db();
        // The cheapest key derivation: these tests are about the studio,
        // not about how long a real database takes to unlock.
        db.config.kdf_config = KdfConfig::Aes { rounds: 100 };
        let mut file = File::create(&path).unwrap();
        db.save(&mut file, DatabaseKey::new().with_password(MASTER))
            .unwrap();
        path
    }

    fn wait_for_open(studio: &mut KpStudio) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        while studio.opening.is_some() && Instant::now() < deadline {
            if let Some(status) = studio.poll() {
                return Some(status);
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }

    fn type_password(studio: &mut KpStudio, password: &str) {
        for c in password.chars() {
            studio.handle_key(key(KeyCode::Char(c)));
        }
        studio.handle_key(key(KeyCode::Enter));
    }

    #[test]
    fn opens_a_real_file_with_the_right_password() {
        let path = saved_copy("ok");
        let mut studio = KpStudio::default();
        studio.open(&path);
        type_password(&mut studio, MASTER);
        let status = wait_for_open(&mut studio);
        let _ = std::fs::remove_file(&path);

        assert_eq!(status.as_deref(), Some("Base abierta: 5 entradas"));
        assert!(studio.is_unlocked());
        assert_eq!(labels(&studio)[0], "Trabajo");
    }

    #[test]
    fn wrong_password_returns_to_the_prompt_with_an_error() {
        let path = saved_copy("mal");
        let mut studio = KpStudio::default();
        studio.open(&path);
        type_password(&mut studio, "otra-clave");
        let status = wait_for_open(&mut studio);
        let _ = std::fs::remove_file(&path);

        assert!(status.is_some_and(|text| text.starts_with("Clave incorrecta")));
        assert!(!studio.is_unlocked());
        let unlock = studio.unlock.as_ref().unwrap();
        assert_eq!(unlock.typed_chars(), 0);
        assert!(unlock.error.is_some());
    }

    /// A database written by KeePassXC itself, in the older KDBX 3 format.
    fn keepassxc_fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kdbx3-keepassxc.kdbx")
    }

    #[test]
    fn opens_a_kdbx3_file_written_by_keepassxc() {
        let mut studio = KpStudio::default();
        studio.open(&keepassxc_fixture());
        type_password(&mut studio, MASTER);
        let status = wait_for_open(&mut studio);

        assert_eq!(status.as_deref(), Some("Base abierta: 1 entradas"));
        assert_eq!(labels(&studio), ["Grupo", "  Entrada"]);
        select(&mut studio, "Entrada");
        assert_eq!(value_of(&studio, "Usuario").as_deref(), Some("usuario"));
        assert_eq!(value_of(&studio, "Clave").as_deref(), Some(MASK));
    }

    #[test]
    fn wrong_password_on_kdbx3_is_reported_as_such() {
        let mut studio = KpStudio::default();
        studio.open(&keepassxc_fixture());
        type_password(&mut studio, "otra-clave");
        let status = wait_for_open(&mut studio);

        assert!(status.is_some_and(|text| text.starts_with("Clave incorrecta")));
        assert!(!studio.is_unlocked());
    }

    #[test]
    fn opening_does_not_modify_the_file() {
        let path = saved_copy("intacta");
        let before = std::fs::read(&path).unwrap();
        let mut studio = KpStudio::default();
        studio.open(&path);
        type_password(&mut studio, MASTER);
        wait_for_open(&mut studio);
        studio.close();
        let after = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(before, after);
    }
}
