//! `:@notes`: opens on a blank note, ready to type. Notes are plain `.md`
//! files in one folder, saved on their own shortly after the last key; the
//! title is whatever the first line says. Every letter is text here, so
//! finding another note takes a Ctrl key.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent};

use crate::{
    studio::atomic_write,
    text_editor::{is_ctrl, EditorKey, TextEditor},
};

const SAVE_AFTER: Duration = Duration::from_millis(800);

pub enum NotesOutcome {
    Stay,
    Closed,
    /// Copy the whole note to the clipboard.
    Copy,
    /// Move this note to the trash.
    Delete(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub struct NoteEntry {
    pub path: PathBuf,
    pub text: String,
    pub modified: SystemTime,
}

impl NoteEntry {
    pub fn title(&self) -> &str {
        title(&self.text)
    }
}

/// The list to find a note, open over the current one.
#[derive(Default)]
pub struct NoteList {
    pub filter: String,
    pub cursor: usize,
    entries: Vec<NoteEntry>,
    pub confirm_delete: bool,
}

impl NoteList {
    /// Notes holding every word of the filter, latest first.
    pub fn matches(&self) -> Vec<&NoteEntry> {
        let filter = fold(&self.filter);
        let words: Vec<&str> = filter.split_whitespace().collect();
        self.entries
            .iter()
            .filter(|entry| {
                let text = fold(&entry.text);
                words.iter().all(|word| text.contains(word))
            })
            .collect()
    }
}

#[derive(Default)]
pub struct Notes {
    pub active: bool,
    dir: PathBuf,
    pub editor: TextEditor,
    /// Where the current note lives. None until it has something to save.
    path: Option<PathBuf>,
    /// The text as last read or written.
    saved: String,
    last_edit: Option<Instant>,
    pub list: Option<NoteList>,
    pub message: String,
}

impl Notes {
    pub fn open(&mut self, dir: PathBuf) {
        *self = Self {
            active: true,
            dir,
            ..Self::default()
        };
    }

    pub fn title(&self) -> &str {
        title(self.editor.text())
    }

    pub fn is_new(&self) -> bool {
        self.path.is_none() && self.editor.text().is_empty()
    }

    pub fn is_dirty(&self) -> bool {
        self.editor.text() != self.saved
    }

    /// Saves once the user stops typing. Called on every tick.
    pub fn poll(&mut self) {
        if self.last_edit.is_some_and(|at| at.elapsed() >= SAVE_AFTER) {
            self.save();
        }
    }

    pub fn busy(&self) -> bool {
        self.last_edit.is_some()
    }

    /// Writes the note if it changed. Returns whether nothing is left
    /// unsaved; when it fails the reason is in `message`.
    pub fn save(&mut self) -> bool {
        self.last_edit = None;
        match self.write() {
            Ok(()) => true,
            Err(err) => {
                self.message = format!("No se pudo guardar: {err:#}");
                false
            }
        }
    }

    fn write(&mut self) -> Result<()> {
        let text = self.editor.text();
        if text == self.saved || (self.path.is_none() && text.trim().is_empty()) {
            return Ok(());
        }
        let mut target = self.path.clone();
        if let Some(path) = &target {
            match fs::read_to_string(path) {
                Ok(on_disk) if on_disk == self.saved => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                // Someone else wrote it meanwhile: keep both versions.
                _ => {
                    target = None;
                    self.message =
                        String::from("La nota cambio desde otro programa: esta se guardo aparte");
                }
            }
        }
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("No se pudo crear {}", self.dir.display()))?;
        let path = target.unwrap_or_else(|| new_note_path(&self.dir));
        atomic_write(&path, text)?;
        self.saved = text.to_string();
        self.path = Some(path);
        Ok(())
    }

    fn load(&mut self, path: Option<PathBuf>, text: String) {
        self.saved = text.clone();
        self.editor.set(text);
        self.path = path;
        self.last_edit = None;
        self.list = None;
        self.message.clear();
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> NotesOutcome {
        self.message.clear();
        let ctrl = is_ctrl(&key);
        if ctrl && key.code == KeyCode::Char('n') {
            if self.save() {
                self.load(None, String::new());
            }
            return NotesOutcome::Stay;
        }
        if self.list.is_some() {
            return self.handle_list_key(key, ctrl);
        }
        match key.code {
            KeyCode::Esc => {
                if self.save() {
                    self.active = false;
                    return NotesOutcome::Closed;
                }
            }
            KeyCode::Char('o' | 'f') if ctrl => {
                if self.save() {
                    self.open_list();
                }
            }
            KeyCode::Char('c') if ctrl => return NotesOutcome::Copy,
            KeyCode::Tab => self.paste("  "),
            _ => {
                if self.editor.handle_key(key) == EditorKey::Changed {
                    self.last_edit = Some(Instant::now());
                }
            }
        }
        NotesOutcome::Stay
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(list) = self.list.as_mut() {
            list.filter.extend(text.chars().filter(|c| !c.is_control()));
            list.cursor = 0;
        } else {
            self.editor.paste(text);
            self.last_edit = Some(Instant::now());
        }
    }

    fn open_list(&mut self) {
        match read_notes(&self.dir) {
            Ok(entries) => {
                self.list = Some(NoteList {
                    entries,
                    ..NoteList::default()
                });
            }
            Err(err) => self.message = format!("{err:#}"),
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent, ctrl: bool) -> NotesOutcome {
        let Some(list) = self.list.as_mut() else {
            return NotesOutcome::Stay;
        };
        let armed = std::mem::take(&mut list.confirm_delete);
        let count = list.matches().len();
        let selected = list.matches().get(list.cursor).copied().cloned();
        match key.code {
            // Esc also takes back a delete that was not confirmed.
            KeyCode::Esc if armed => {}
            KeyCode::Esc => self.list = None,
            KeyCode::Char('o' | 'f') if ctrl => self.list = None,
            KeyCode::Up => list.cursor = list.cursor.saturating_sub(1),
            KeyCode::Down => list.cursor = (list.cursor + 1).min(count.saturating_sub(1)),
            KeyCode::Enter => {
                if let Some(entry) = selected {
                    self.load(Some(entry.path), entry.text);
                }
            }
            KeyCode::Char('x') if ctrl => {
                if let Some(entry) = selected {
                    if armed {
                        return NotesOutcome::Delete(entry.path);
                    }
                    list.confirm_delete = true;
                }
            }
            KeyCode::Backspace => {
                list.filter.pop();
                list.cursor = 0;
            }
            KeyCode::Char(c) if !ctrl => {
                list.filter.push(c);
                list.cursor = 0;
            }
            _ => {}
        }
        NotesOutcome::Stay
    }

    /// Drops a note that was just moved to the trash.
    pub fn forget(&mut self, path: &Path) {
        if let Some(list) = self.list.as_mut() {
            list.entries.retain(|entry| entry.path != path);
            let last = list.matches().len().saturating_sub(1);
            list.cursor = list.cursor.min(last);
        }
        if self.path.as_deref() == Some(path) {
            let list = self.list.take();
            self.load(None, String::new());
            self.list = list;
        }
    }
}

/// The folder the notes live in, `custom` or the one next to the config.
pub fn notes_dir(custom: &str) -> Result<PathBuf> {
    if !custom.trim().is_empty() {
        return Ok(PathBuf::from(custom.trim()));
    }
    Ok(dirs::config_dir()
        .context("No se pudo resolver la carpeta de config")?
        .join("mdnav")
        .join("notes"))
}

fn new_note_path(dir: &Path) -> PathBuf {
    let stamp = chrono::Local::now().format("%Y-%m-%d-%H%M%S").to_string();
    let mut path = dir.join(format!("{stamp}.md"));
    let mut attempt = 2;
    while path.exists() {
        path = dir.join(format!("{stamp}-{attempt}.md"));
        attempt += 1;
    }
    path
}

fn read_notes(dir: &Path) -> Result<Vec<NoteEntry>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("No se pudo leer {}", dir.display()));
        }
    };
    let mut notes: Vec<NoteEntry> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .filter_map(|path| {
            Some(NoteEntry {
                text: fs::read_to_string(&path).ok()?,
                modified: fs::metadata(&path).ok()?.modified().ok()?,
                path,
            })
        })
        .collect();
    notes.sort_by(|a, b| (b.modified, &b.path).cmp(&(a.modified, &a.path)));
    Ok(notes)
}

/// The first line with something in it, without its Markdown heading marks.
fn title(text: &str) -> &str {
    text.lines()
        .map(|line| line.trim_start_matches('#').trim())
        .find(|line| !line.is_empty())
        .unwrap_or("(vacia)")
}

/// Lowercase and without the Spanish accents, so `reunion` finds `Reunión`.
fn fold(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' => 'a',
            'é' => 'e',
            'í' => 'i',
            'ó' => 'o',
            'ú' | 'ü' => 'u',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn notes(label: &str) -> Notes {
        let dir = std::env::temp_dir().join(format!("mdnav-notes-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut notes = Notes::default();
        notes.open(dir);
        notes
    }

    fn write(notes: &mut Notes, text: &str) {
        for c in text.chars() {
            press(notes, KeyCode::Char(c));
        }
    }

    fn press(notes: &mut Notes, code: KeyCode) -> NotesOutcome {
        notes.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(notes: &mut Notes, c: char) -> NotesOutcome {
        notes.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn found(notes: &Notes) -> Vec<String> {
        let list = notes.list.as_ref().unwrap();
        list.matches()
            .iter()
            .map(|entry| entry.title().to_string())
            .collect()
    }

    #[test]
    fn typing_and_leaving_saves_and_an_empty_note_leaves_no_file() {
        let mut notes = notes("save");
        assert!(matches!(
            press(&mut notes, KeyCode::Esc),
            NotesOutcome::Closed
        ));
        assert!(!notes.dir.exists());

        let dir = notes.dir.clone();
        notes.open(dir.clone());
        write(&mut notes, "q hola");
        assert!(notes.is_dirty());
        press(&mut notes, KeyCode::Esc);
        assert!(!notes.active);
        assert_eq!(read_notes(&dir).unwrap()[0].text, "q hola");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_list_searches_all_the_text_ignoring_accents() {
        let mut notes = notes("search");
        write(&mut notes, "# Reunión");
        press(&mut notes, KeyCode::Enter);
        write(&mut notes, "llamar a Ana");
        ctrl(&mut notes, 'n');
        assert!(notes.is_new());
        write(&mut notes, "compras");
        ctrl(&mut notes, 'o');
        assert_eq!(found(&notes).len(), 2);

        write(&mut notes, "ana reunion");
        assert_eq!(found(&notes), ["Reunión"]);
        press(&mut notes, KeyCode::Enter);
        assert_eq!(notes.title(), "Reunión");
        assert!(notes.list.is_none() && !notes.is_dirty());
        fs::remove_dir_all(&notes.dir).unwrap();
    }

    #[test]
    fn deleting_asks_twice() {
        let mut notes = notes("delete");
        write(&mut notes, "borrame");
        ctrl(&mut notes, 'o');
        assert!(matches!(ctrl(&mut notes, 'x'), NotesOutcome::Stay));
        press(&mut notes, KeyCode::Esc);
        assert!(notes.list.is_some());
        ctrl(&mut notes, 'x');
        let NotesOutcome::Delete(path) = ctrl(&mut notes, 'x') else {
            panic!("the second Ctrl+X deletes");
        };
        notes.forget(&path);
        assert!(found(&notes).is_empty());
        // The open note was that one: it must not come back on the next save.
        assert!(notes.is_new() && !notes.is_dirty());
        fs::remove_dir_all(&notes.dir).unwrap();
    }

    #[test]
    fn a_note_changed_elsewhere_is_not_overwritten() {
        let mut notes = notes("conflict");
        write(&mut notes, "mio");
        assert!(notes.save());
        fs::write(notes.path.as_ref().unwrap(), "de otro").unwrap();
        write(&mut notes, " mas");
        assert!(notes.save());
        let mut texts: Vec<_> = read_notes(&notes.dir)
            .unwrap()
            .into_iter()
            .map(|note| note.text)
            .collect();
        texts.sort();
        assert_eq!(texts, ["de otro", "mio mas"]);
        fs::remove_dir_all(&notes.dir).unwrap();
    }
}
