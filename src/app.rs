use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};

use crate::{
    clipboard,
    config::{config_path, trash_dir, AppConfig, TreeInfoMode, TreeSortMode},
    docs::{
        collect_dir_tree, collect_markdown_tree, copy_path, has_subdirs, is_keepass_file,
        move_path, parent_dir_if_within, DocItem,
    },
    http::{self, HttpResponse},
    keepass_studio::{KpOutcome, KpStudio},
    markdown::{
        load_preview, mermaid_terminal_canvas, opens_externally, MermaidBlock, MermaidCanvas,
        PreviewDocument,
    },
    notes::{self, Notes, NotesOutcome},
    postman, sql,
    sql_form::{SqlConnForm, SqlFormMode, SqlFormTest},
    sql_studio::{self, SqlExitPrompt, SqlFocus, SqlPrompt, SqlPromptKind, SqlRow, SqlStudio},
    studio::{self, StudioPanel, StudioPrompt},
    text_editor::{is_ctrl, EditorKey},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Focus {
    Tree,
    Preview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FullscreenPanel {
    None,
    Tree,
    Preview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MermaidOutputMode {
    Terminal,
    Html,
    Web,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Overlay {
    None,
    Help,
    MermaidSelect,
    MermaidOutput,
    MermaidTerminalView,
    WebLink,
    Search,
    Toc,
    Grep,
    CommandPalette,
    RecentFiles,
    Marks,
    Find,
    Create,
    Git,
    Rename,
    DestPicker,
    Alert,
}

/// The single reversible file operation kept around for `undo`. Nothing is ever
/// hard-deleted: a delete parks the item in the trash and an undone copy goes
/// to the trash as well, so a wrong `u` cannot destroy anything either.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LastOperation {
    Delete { trashed: PathBuf, original: PathBuf },
    Moved { from: PathBuf, to: PathBuf },
    Copied { created: PathBuf },
}

/// Trash entries older than this are pruned on startup so undo storage stays
/// bounded without ever surprising a user who deleted something last week.
const TRASH_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// One entry of the destination folder shown next to the picker tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PickerPreviewEntry {
    pub name: String,
    pub is_dir: bool,
    /// True when the entry has the same name as the item being moved or
    /// copied, so confirming here would hit an existing path.
    pub collides: bool,
}

/// Upper bound on preview rows: big folders must not slow the picker down.
const PICKER_PREVIEW_LIMIT: usize = 200;
const GREP_RESULT_LIMIT: usize = 300;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GrepResult {
    pub path: PathBuf,
    pub line_index: usize,
    pub line_text: String,
    pub match_ordinal: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BookmarkResult {
    pub path: PathBuf,
    pub label: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileOpKind {
    Move,
    Copy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CreateKind {
    Folder,
    File,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CreateStep {
    ChooseKind,
    EnterName,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitState {
    CommandList,
    Output,
    CommitInput,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitStatusKind {
    Ignored,
    Untracked,
    Modified,
    Staged,
    Renamed,
    Deleted,
    Conflicted,
}

impl GitStatusKind {
    fn priority(self) -> u8 {
        match self {
            Self::Ignored => 1,
            Self::Untracked => 2,
            Self::Modified => 3,
            Self::Staged => 4,
            Self::Renamed => 5,
            Self::Deleted => 6,
            Self::Conflicted => 7,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HelpSection {
    Shortcuts,
    Settings,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreviewCursor {
    pub line: usize,
    pub column: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SelectionState {
    pub anchor: PreviewCursor,
    pub cursor: PreviewCursor,
    pub preferred_column: usize,
    pub previous_fullscreen: FullscreenPanel,
    pub anchored: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponseTab {
    Body,
    Headers,
    Info,
}

pub const RESPONSE_TABS: [ResponseTab; 3] =
    [ResponseTab::Body, ResponseTab::Headers, ResponseTab::Info];

/// HTTP state that outlives a single `App`: Shift+E relaunches the app after
/// the editor closes, and responses or a request on the wire must survive it.
#[derive(Default)]
pub struct HttpSession {
    pub responses: HashMap<PathBuf, HttpResponse>,
    pub in_flight: Option<http::InFlight>,
    /// Request to reopen in `:@http` after the raw YAML editor relaunches the app.
    pub reopen_studio: Option<PathBuf>,
}

/// The open file when it is a request of an OpenCollection.
pub struct HttpView {
    pub collection_root: PathBuf,
    pub request_path: PathBuf,
    /// `None` when the YAML could not be read as a request.
    pub spec: Option<http::HttpRequestSpec>,
    pub environment: Option<String>,
    pub environments: Vec<http::Environment>,
}

pub struct HttpState {
    pub session: HttpSession,
    pub view: Option<HttpView>,
    /// Inside the preview focus, true when the response pane has it.
    pub response_focus: bool,
    pub response_tab: ResponseTab,
    pub response_scroll: usize,
}

impl Default for HttpState {
    fn default() -> Self {
        Self {
            session: HttpSession::default(),
            view: None,
            response_focus: false,
            response_tab: ResponseTab::Body,
            response_scroll: 0,
        }
    }
}

pub struct App {
    pub root: PathBuf,
    pub items: Vec<DocItem>,
    pub selected_index: usize,
    pub current_file: Option<PathBuf>,
    pub preview: PreviewDocument,
    pub preview_scroll: usize,
    pub json_viewer_active: bool,
    pub json_viewer_raw: String,
    pub json_viewer_pretty: String,
    pub json_viewer_error: Option<String>,
    pub json_viewer_processed: bool,
    pub json_confirm_clear: bool,
    pub expanded_dirs: BTreeSet<PathBuf>,
    pub focus: Focus,
    pub fullscreen: FullscreenPanel,
    pub split_level: u8,
    pub overlay: Overlay,
    pub mermaid_selected_index: usize,
    pub mermaid_output_selected_index: usize,
    pub mermaid_active_index: usize,
    pub mermaid_canvas: MermaidCanvas,
    pub mermaid_canvas_x: usize,
    pub mermaid_canvas_y: usize,
    pub mermaid_selected_node: Option<usize>,
    pub config: AppConfig,
    pub help_section: HelpSection,
    pub web_link_popup: Option<String>,
    pub selector_path: Option<PathBuf>,
    pub pending_cd: Option<PathBuf>,
    pub pending_external_edit: Option<PathBuf>,
    pub selection: Option<SelectionState>,
    pub running: bool,
    pub status: String,
    pub search_query: String,
    pub search_results: Vec<usize>, // indices into items
    pub search_cursor: usize,       // index into search_results
    // Move / copy destination picker
    pub file_op_kind: Option<FileOpKind>,
    pub file_op_source: Option<PathBuf>,
    pub picker_dirs: Vec<DocItem>, // currently visible directory nodes
    pub picker_expanded: BTreeSet<PathBuf>, // expanded directories in the picker
    pub picker_cursor: usize,      // index into picker_dirs
    pub picker_preview: Vec<PickerPreviewEntry>, // contents of the highlighted directory
    pub picker_preview_total: usize, // entries before truncation
    pub picker_preview_error: Option<String>, // set when the directory is unreadable
    /// Last reversible file operation, consumed by `undo`.
    pub last_operation: Option<LastOperation>,
    pub toc_entries: Vec<(usize, String)>, // (line_index, heading text)
    pub toc_cursor: usize,
    pub preview_link_cursor: Option<usize>, // index into preview.links
    // Command palette
    pub palette_query: String,
    pub palette_cursor: usize,
    /// When true the palette lists every command instead of the recent ones.
    pub palette_show_all: bool,
    // Alert popup
    pub alert_message: String,
    // Find in file
    pub find_query: String,
    pub find_results: Vec<usize>, // line indices in preview
    pub find_cursor: usize,
    pub active_find_query: String,
    pub grep_query: String,
    pub grep_results: Vec<GrepResult>,
    pub grep_cursor: usize,
    pub recent_file_cursor: usize,
    pub marks_query: String,
    pub marks_results: Vec<BookmarkResult>,
    pub marks_cursor: usize,
    // Create
    pub create_kind: CreateKind,
    pub create_name: String,
    pub create_step: CreateStep,
    // Rename
    pub rename_input: String,
    // Git
    pub git_cursor: usize,
    pub git_output: Vec<String>,
    pub git_output_scroll: usize,
    pub git_available: bool,
    pub git_state: GitState,
    pub git_commit_input: String,
    pub settings_cursor: usize,
    pub file_mtime: Option<SystemTime>,
    pub tree_sig: u64,
    pub pending_go_up: bool,
    pub pending_delete: Option<PathBuf>,
    pub tree_info_cache: HashMap<PathBuf, String>,
    pub line_count_cache: HashMap<PathBuf, (SystemTime, usize)>,
    pub git_status_cache: HashMap<PathBuf, GitStatusKind>,
    pub http: HttpState,
    pub studio: studio::HttpStudio,
    pub sql: SqlStudio,
    pub kp: KpStudio,
    pub notes: Notes,
}

impl App {
    pub fn new(root: PathBuf, config: AppConfig) -> Result<Self> {
        let mut expanded_dirs = BTreeSet::new();
        expanded_dirs.insert(root.clone());

        let mut items =
            collect_markdown_tree(&root, &expanded_dirs, config.only_mds, &config.tree_sort)?;
        inject_bookmarks(&mut items, &config);
        let selected_index = items
            .iter()
            .position(|item| !item.is_dir && !item.is_bookmark)
            .unwrap_or(0);
        // Start on the welcome screen. Opening the first document automatically
        // makes the initial view feel arbitrary, especially in large folders.
        let current_file: Option<PathBuf> = None;
        let preview = PreviewDocument::default();

        let file_mtime = current_file.as_ref().and_then(|p| get_file_mtime(p));
        let tree_sig = compute_tree_sig(&root, &expanded_dirs);

        let mut app = Self {
            root,
            items,
            selected_index,
            current_file,
            preview,
            preview_scroll: 0,
            json_viewer_active: false,
            json_viewer_raw: String::new(),
            json_viewer_pretty: String::new(),
            json_viewer_error: None,
            json_viewer_processed: false,
            json_confirm_clear: false,
            expanded_dirs,
            focus: Focus::Tree,
            fullscreen: FullscreenPanel::None,
            split_level: 3,
            overlay: Overlay::None,
            mermaid_selected_index: 0,
            mermaid_output_selected_index: 0,
            mermaid_active_index: 0,
            mermaid_canvas: MermaidCanvas::default(),
            mermaid_canvas_x: 0,
            mermaid_canvas_y: 0,
            mermaid_selected_node: None,
            config,
            help_section: HelpSection::Shortcuts,
            web_link_popup: None,
            selector_path: None,
            pending_cd: None,
            pending_external_edit: None,
            selection: None,
            running: true,
            status: String::from("Listo"),
            search_query: String::new(),
            search_results: Vec::new(),
            search_cursor: 0,
            file_op_kind: None,
            file_op_source: None,
            picker_dirs: Vec::new(),
            picker_expanded: BTreeSet::new(),
            picker_cursor: 0,
            picker_preview: Vec::new(),
            picker_preview_total: 0,
            picker_preview_error: None,
            last_operation: None,
            toc_entries: Vec::new(),
            toc_cursor: 0,
            preview_link_cursor: None,
            palette_query: String::new(),
            palette_cursor: 0,
            palette_show_all: false,
            alert_message: String::new(),
            find_query: String::new(),
            find_results: Vec::new(),
            find_cursor: 0,
            active_find_query: String::new(),
            grep_query: String::new(),
            grep_results: Vec::new(),
            grep_cursor: 0,
            recent_file_cursor: 0,
            marks_query: String::new(),
            marks_results: Vec::new(),
            marks_cursor: 0,
            create_kind: CreateKind::File,
            create_name: String::new(),
            create_step: CreateStep::ChooseKind,
            rename_input: String::new(),
            git_cursor: 0,
            git_output: Vec::new(),
            git_output_scroll: 0,
            git_available: git_is_available(),
            git_state: GitState::CommandList,
            git_commit_input: String::new(),
            settings_cursor: 0,
            file_mtime,
            tree_sig,
            pending_go_up: false,
            pending_delete: None,
            tree_info_cache: HashMap::new(),
            line_count_cache: HashMap::new(),
            git_status_cache: HashMap::new(),
            http: HttpState::default(),
            studio: studio::HttpStudio::default(),
            sql: SqlStudio::default(),
            kp: KpStudio::default(),
            notes: Notes::default(),
        };
        app.rebuild_tree_info_cache();
        app.refresh_git_status_cache();
        app.refresh_http_view();
        prune_trash();
        Ok(app)
    }

    /// Text pasted into the terminal. The query field takes it whole, line
    /// breaks included; everywhere else it is typed key by key, as if the
    /// terminal did not tell pasting from typing.
    pub fn handle_paste(&mut self, text: &str) -> Result<()> {
        let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
        if self.overlay == Overlay::None && !self.studio.active && self.sql.active {
            let asking = self.sql.exit_prompt.is_some()
                || self.sql.form.is_some()
                || self.sql.prompt.is_some();
            if asking {
                // One-line fields: a line break must not submit them.
                text.retain(|c| c != '\n');
            } else if self.sql.focus == SqlFocus::Query {
                self.sql.tab_mut().query_input.paste(&text);
                return Ok(());
            } else {
                // Here every letter is a command, and some delete things.
                self.status = String::from("Para pegar, pasa a la query con Tab");
                return Ok(());
            }
        }
        if self.overlay == Overlay::None && self.notes.active {
            self.notes.paste(&text);
            return Ok(());
        }
        for c in text.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '\t' => KeyCode::Tab,
                c => KeyCode::Char(c),
            };
            self.handle_key(KeyEvent::new(code, crossterm::event::KeyModifiers::NONE))?;
        }
        Ok(())
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.kind != KeyEventKind::Press {
            return Ok(());
        }

        if self.overlay != Overlay::None {
            return self.handle_overlay_key(key);
        }

        if self.studio.active {
            return self.handle_studio_key(key);
        }

        if self.sql.active {
            return self.handle_sql_key(key);
        }

        if self.kp.active {
            self.handle_kp_key(key);
            return Ok(());
        }

        if self.notes.active {
            self.handle_notes_key(key);
            return Ok(());
        }

        if self.selection.is_some() {
            return self.handle_selection_key(key);
        }

        if self.json_viewer_active {
            match key.code {
                KeyCode::Esc => {
                    if self.json_confirm_clear {
                        self.json_confirm_clear = false;
                        self.status = String::from("JSON sin cambios");
                        return Ok(());
                    }
                    self.json_viewer_active = false;
                    self.status = String::from("JSON Viewer cerrado");
                    return Ok(());
                }
                KeyCode::Enter if self.json_confirm_clear => {
                    self.json_viewer_raw.clear();
                    self.json_viewer_pretty.clear();
                    self.json_viewer_error = None;
                    self.json_viewer_processed = false;
                    self.json_confirm_clear = false;
                    self.status = String::from("JSON vacio");
                    return Ok(());
                }
                KeyCode::Char('n' | 'x') if self.focus == Focus::Preview => {
                    if self.json_viewer_raw.trim().is_empty() {
                        self.json_viewer_raw.clear();
                        self.json_viewer_pretty.clear();
                        self.json_viewer_error = None;
                        self.json_viewer_processed = false;
                        self.status = String::from("JSON vacio");
                    } else {
                        self.json_confirm_clear = true;
                        self.status =
                            String::from("Descartar el JSON? Enter confirma · Esc cancela");
                    }
                    return Ok(());
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    self.toggle_focus();
                    return Ok(());
                }
                KeyCode::Up => {
                    self.preview_scroll = self.preview_scroll.saturating_sub(1);
                    return Ok(());
                }
                KeyCode::Down => {
                    self.preview_scroll = self.preview_scroll.saturating_add(1);
                    return Ok(());
                }
                KeyCode::PageUp => {
                    self.preview_scroll = self.preview_scroll.saturating_sub(20);
                    return Ok(());
                }
                KeyCode::PageDown => {
                    self.preview_scroll = self.preview_scroll.saturating_add(20);
                    return Ok(());
                }
                KeyCode::Char(')') => {
                    if self.fullscreen == FullscreenPanel::Preview {
                        self.fullscreen = FullscreenPanel::None;
                    } else {
                        self.fullscreen = FullscreenPanel::Preview;
                        self.focus = Focus::Preview;
                    }
                    self.preview_scroll = 0;
                    return Ok(());
                }
                KeyCode::F(5) => {
                    self.process_json_viewer();
                    return Ok(());
                }
                KeyCode::Enter if self.focus == Focus::Preview => {
                    self.process_json_viewer();
                    return Ok(());
                }
                KeyCode::Char('y' | 'Y') if self.focus == Focus::Preview => {
                    let copied = clipboard::set(&self.json_viewer_pretty, false);
                    self.status =
                        if self.json_viewer_processed && self.json_viewer_error.is_none() && copied
                        {
                            format!(
                                "JSON formateado copiado ({} caracteres)",
                                self.json_viewer_pretty.chars().count()
                            )
                        } else if !self.json_viewer_processed || self.json_viewer_error.is_some() {
                            String::from("Procesa un JSON valido antes de copiarlo")
                        } else {
                            String::from("No se pudo copiar el JSON al portapapeles")
                        };
                    return Ok(());
                }
                KeyCode::Backspace if self.focus == Focus::Tree => {
                    self.json_viewer_raw.pop();
                    self.json_viewer_processed = false;
                    self.json_viewer_error = None;
                    return Ok(());
                }
                KeyCode::Enter if self.focus == Focus::Tree => {
                    self.json_viewer_raw.push('\n');
                    self.json_viewer_processed = false;
                    self.json_viewer_error = None;
                    return Ok(());
                }
                KeyCode::Char(ch)
                    if self.focus == Focus::Tree
                        && !key
                            .modifiers
                            .contains(crossterm::event::KeyModifiers::CONTROL)
                        && !key.modifiers.contains(crossterm::event::KeyModifiers::ALT) =>
                {
                    self.json_viewer_raw.push(ch);
                    self.json_viewer_processed = false;
                    self.json_viewer_error = None;
                    return Ok(());
                }
                _ => return Ok(()),
            }
        }

        let was_pending_go_up = self.pending_go_up;
        self.pending_go_up = false;

        if self.pending_delete.is_some() {
            match key.code {
                KeyCode::Enter => {
                    self.confirm_delete()?;
                    return Ok(());
                }
                KeyCode::Esc | KeyCode::Char('X') => {
                    self.pending_delete = None;
                    self.status = String::from("Delete cancelled");
                    return Ok(());
                }
                _ => {
                    self.pending_delete = None;
                }
            }
        }

        if self.focus == Focus::Preview
            && self.http_response_focused()
            && self.handle_response_key(key)?
        {
            return Ok(());
        }

        match key.code {
            KeyCode::Char('?') => self.toggle_help(),
            KeyCode::Char('S') => self.send_http_request()?,
            KeyCode::Esc if self.http_busy() => self.abandon_http_request(),
            KeyCode::Up => match self.focus {
                Focus::Tree => self.move_selection(-1),
                Focus::Preview => self.scroll_preview(-1),
            },
            KeyCode::Down => match self.focus {
                Focus::Tree => self.move_selection(1),
                Focus::Preview => self.scroll_preview(1),
            },
            KeyCode::Tab | KeyCode::BackTab => self.toggle_focus(),
            KeyCode::Char(')') => self.toggle_fullscreen(),
            KeyCode::Char('M') => self.open_mermaid_flow()?,
            KeyCode::Right => self.activate_selected()?,
            KeyCode::Enter if self.focus == Focus::Preview => self.follow_active_link()?,
            KeyCode::Enter => self.enter_selected()?,
            KeyCode::Left | KeyCode::Backspace => {
                if was_pending_go_up && self.focus == Focus::Tree {
                    self.go_up_root()?;
                } else {
                    self.collapse_or_parent()?;
                }
            }
            KeyCode::Char('j') => match self.focus {
                Focus::Tree => self.move_selection(1),
                Focus::Preview => self.scroll_preview(1),
            },
            KeyCode::Char('k') => match self.focus {
                Focus::Tree => self.move_selection(-1),
                Focus::Preview => self.scroll_preview(-1),
            },
            KeyCode::Char('h') => match self.focus {
                Focus::Tree => {
                    if was_pending_go_up {
                        self.go_up_root()?;
                    } else {
                        self.collapse_or_parent()?;
                    }
                }
                Focus::Preview => self.move_link_cursor(-1),
            },
            KeyCode::Char('l') => match self.focus {
                Focus::Tree => self.activate_selected()?,
                Focus::Preview => self.move_link_cursor(1),
            },
            KeyCode::Char('.') if self.focus == Focus::Preview => self.scroll_preview(1),
            KeyCode::Char(',') if self.focus == Focus::Preview => self.scroll_preview(-1),
            KeyCode::PageDown if self.focus == Focus::Preview => self.scroll_preview(20),
            KeyCode::PageUp if self.focus == Focus::Preview => self.scroll_preview(-20),
            KeyCode::Char(']') if self.focus == Focus::Preview => self.move_link_cursor(1),
            KeyCode::Char('[') if self.focus == Focus::Preview => self.move_link_cursor(-1),
            KeyCode::Char('Y') => self.toggle_selection_mode(),
            KeyCode::Char('E') => self.edit_target_in_nano()?,
            KeyCode::Char('n') if self.focus == Focus::Tree => self.open_create(),
            KeyCode::Char('r') if self.focus == Focus::Tree => self.open_rename()?,
            KeyCode::Char('y') if self.focus == Focus::Tree => self.duplicate_selected_item()?,
            KeyCode::Char('x') if self.focus == Focus::Tree => self.request_delete()?,
            KeyCode::Char('R') => self.open_rename()?,
            KeyCode::Char('B') => self.toggle_bookmark()?,
            KeyCode::Char('X') => self.request_delete()?,
            KeyCode::Char('C')
                if key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL) =>
            {
                self.copy_path_to_clipboard()?;
            }
            KeyCode::Char('!') => self.set_split_level(1),
            KeyCode::Char('@') => self.set_split_level(2),
            KeyCode::Char('#') => self.set_split_level(3),
            KeyCode::Char('$') => self.set_split_level(4),
            KeyCode::Char('%') => self.set_split_level(5),
            KeyCode::Char('G') => self.queue_cd_to_target_dir(),
            KeyCode::Char(':') => self.open_command_palette(),
            KeyCode::Char('T') => self.open_toc(),
            KeyCode::Char('u') => self.undo_last_operation()?,
            _ => {}
        }

        Ok(())
    }

    fn handle_selection_key(&mut self, key: KeyEvent) -> Result<()> {
        let shift = key
            .modifiers
            .contains(crossterm::event::KeyModifiers::SHIFT);
        let anchored = self.selection.map(|s| s.anchored).unwrap_or(false);
        let extend = shift || anchored;
        match key.code {
            KeyCode::Esc | KeyCode::Char('Y') => self.exit_selection_mode(),
            KeyCode::Char('y') => {
                if anchored {
                    self.copy_selected_text()?;
                } else {
                    if let Some(s) = self.selection.as_mut() {
                        s.anchor = s.cursor;
                        s.anchored = true;
                    }
                    self.status = String::from("Select: ON — mover extiende, y para copiar");
                }
            }
            KeyCode::Left | KeyCode::Char('h') => self.move_selection_cursor(-1, 0, extend),
            KeyCode::Right | KeyCode::Char('l') => self.move_selection_cursor(1, 0, extend),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection_cursor(0, -1, extend),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection_cursor(0, 1, extend),
            _ => {}
        }

        Ok(())
    }

    fn handle_overlay_key(&mut self, key: KeyEvent) -> Result<()> {
        match self.overlay {
            Overlay::Help => match key.code {
                KeyCode::Char('?') | KeyCode::Esc => self.close_overlay("Ayuda cerrada"),
                KeyCode::Left | KeyCode::Char('h') => self.help_section = HelpSection::Shortcuts,
                KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => {
                    self.help_section = HelpSection::Settings
                }
                KeyCode::BackTab => self.help_section = HelpSection::Shortcuts,
                KeyCode::Up | KeyCode::Char('k') if self.help_section == HelpSection::Settings => {
                    self.settings_cursor = self.settings_cursor.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j')
                    if self.help_section == HelpSection::Settings =>
                {
                    self.settings_cursor = (self.settings_cursor + 1).min(3);
                }
                KeyCode::Enter | KeyCode::Char(' ')
                    if self.help_section == HelpSection::Settings =>
                {
                    match self.settings_cursor {
                        0 => self.toggle_only_mds()?,
                        1 => self.toggle_editor()?,
                        2 => self.toggle_language()?,
                        3 => self.toggle_show_bookmarks()?,
                        _ => {}
                    }
                }
                _ => {}
            },
            Overlay::MermaidSelect => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.close_overlay("Seleccion Mermaid cancelada")
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.mermaid_selected_index = self.mermaid_selected_index.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max_index = self.preview.mermaid_diagrams.len().saturating_sub(1);
                    self.mermaid_selected_index = (self.mermaid_selected_index + 1).min(max_index);
                }
                KeyCode::Enter => {
                    self.mermaid_active_index = self.mermaid_selected_index;
                    self.overlay = Overlay::MermaidOutput;
                    self.mermaid_output_selected_index = 0;
                    self.status = String::from("Elegi salida Mermaid");
                }
                _ => {}
            },
            Overlay::MermaidOutput => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => self.close_overlay("Salida Mermaid cancelada"),
                KeyCode::Up | KeyCode::Char('k') => {
                    self.mermaid_output_selected_index =
                        self.mermaid_output_selected_index.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.mermaid_output_selected_index =
                        (self.mermaid_output_selected_index + 1).min(2);
                }
                KeyCode::Enter => {
                    let mode = match self.mermaid_output_selected_index {
                        0 => MermaidOutputMode::Terminal,
                        1 => MermaidOutputMode::Html,
                        _ => MermaidOutputMode::Web,
                    };
                    self.open_mermaid_output(self.mermaid_active_index, mode)?;
                }
                _ => {}
            },
            Overlay::MermaidTerminalView => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('M') => {
                    self.close_overlay("Vista Mermaid cerrada")
                }
                KeyCode::Tab => self.cycle_mermaid_node(true),
                KeyCode::BackTab => self.cycle_mermaid_node(false),
                KeyCode::Enter => self.open_selected_node_url()?,
                KeyCode::Up | KeyCode::Char('k') => self.pan_mermaid(0, -1),
                KeyCode::Down | KeyCode::Char('j') => self.pan_mermaid(0, 1),
                KeyCode::Left | KeyCode::Char('h') => self.pan_mermaid(-4, 0),
                KeyCode::Right | KeyCode::Char('l') => self.pan_mermaid(4, 0),
                _ => {}
            },
            Overlay::WebLink => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                    self.web_link_popup = None;
                    self.close_overlay("Popup de link cerrado");
                }
                _ => {}
            },
            Overlay::Toc => match key.code {
                KeyCode::Esc | KeyCode::Char('T') | KeyCode::Char('q') => {
                    self.close_overlay("TOC cerrado")
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.toc_cursor = self.toc_cursor.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.toc_cursor =
                        (self.toc_cursor + 1).min(self.toc_entries.len().saturating_sub(1));
                }
                KeyCode::Enter => self.jump_to_toc_entry(),
                _ => {}
            },
            Overlay::Search => match key.code {
                KeyCode::Esc => self.close_search(),
                KeyCode::Enter => self.confirm_search(),
                KeyCode::Backspace => {
                    self.search_query.pop();
                    self.update_search_results();
                }
                KeyCode::Down => self.move_search_cursor(1),
                KeyCode::Up => self.move_search_cursor(-1),
                KeyCode::Char(c) => {
                    self.search_query.push(c);
                    self.update_search_results();
                }
                _ => {}
            },
            Overlay::DestPicker => match key.code {
                KeyCode::Esc => self.close_dest_picker("Operacion cancelada"),
                KeyCode::Enter => self.confirm_dest_picker(),
                KeyCode::Down | KeyCode::Char('j') => self.move_picker_cursor(1),
                KeyCode::Up | KeyCode::Char('k') => self.move_picker_cursor(-1),
                KeyCode::Right | KeyCode::Char('l') => self.expand_picker_dir(),
                KeyCode::Left | KeyCode::Char('h') => self.collapse_picker_dir(),
                _ => {}
            },
            Overlay::Alert => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                    self.alert_message.clear();
                    self.close_overlay("Aviso cerrado");
                }
                _ => {}
            },
            Overlay::CommandPalette => match key.code {
                KeyCode::Esc => self.close_overlay("Palette cerrada"),
                KeyCode::Enter => {
                    let keep_open = self.confirm_palette_command()?;
                    // Close the palette unless the command opened another overlay
                    // (create, git, dest picker, ...). Otherwise action commands
                    // like delete or copypath would stay hidden behind it.
                    if !keep_open && self.overlay == Overlay::CommandPalette {
                        self.overlay = Overlay::None;
                    }
                }
                KeyCode::Backspace => {
                    self.palette_query.pop();
                    self.update_palette_cursor();
                }
                KeyCode::Down => self.move_palette_cursor(1),
                KeyCode::Up => self.move_palette_cursor(-1),
                KeyCode::Char(c) => {
                    self.palette_query.push(c);
                    self.update_palette_cursor();
                }
                _ => {}
            },
            Overlay::Find => match key.code {
                KeyCode::Esc => self.close_overlay("Búsqueda en archivo cerrada"),
                KeyCode::Enter => self.confirm_find(),
                KeyCode::Backspace => {
                    self.find_query.pop();
                    self.update_find_results();
                }
                KeyCode::Down => self.move_find_cursor(1),
                KeyCode::Up => self.move_find_cursor(-1),
                KeyCode::Char(c) => {
                    self.find_query.push(c);
                    self.update_find_results();
                }
                _ => {}
            },
            Overlay::Grep => match key.code {
                KeyCode::Esc => self.close_grep(),
                KeyCode::Enter => self.confirm_grep()?,
                KeyCode::Backspace => {
                    self.grep_query.pop();
                    self.update_grep_results();
                }
                KeyCode::Down | KeyCode::Char('j') => self.move_grep_cursor(1),
                KeyCode::Up | KeyCode::Char('k') => self.move_grep_cursor(-1),
                KeyCode::Char(c) => {
                    self.grep_query.push(c);
                    self.update_grep_results();
                }
                _ => {}
            },
            Overlay::RecentFiles => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => self.close_overlay("Recent files cerrado"),
                KeyCode::Up | KeyCode::Char('k') => self.move_recent_file_cursor(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_recent_file_cursor(1),
                KeyCode::Enter => self.open_recent_file()?,
                _ => {}
            },
            Overlay::Marks => match key.code {
                KeyCode::Esc => self.close_marks(),
                KeyCode::Enter => self.open_mark()?,
                KeyCode::Backspace => {
                    self.marks_query.pop();
                    self.update_marks_results();
                }
                KeyCode::Up | KeyCode::Char('k') => self.move_marks_cursor(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_marks_cursor(1),
                KeyCode::Char(c) => {
                    self.marks_query.push(c);
                    self.update_marks_results();
                }
                _ => {}
            },
            Overlay::Create => match key.code {
                KeyCode::Esc => self.close_overlay("Crear cancelado"),
                KeyCode::Up | KeyCode::Down if self.create_step == CreateStep::ChooseKind => {
                    self.create_kind = match self.create_kind {
                        CreateKind::Folder => CreateKind::File,
                        CreateKind::File => CreateKind::Folder,
                    };
                }
                KeyCode::Enter if self.create_step == CreateStep::ChooseKind => {
                    self.create_step = CreateStep::EnterName;
                    self.create_name.clear();
                    self.status = match self.create_kind {
                        CreateKind::Folder => String::from("Nombre de la carpeta:"),
                        CreateKind::File => String::from("Nombre del archivo:"),
                    };
                }
                KeyCode::Enter if self.create_step == CreateStep::EnterName => {
                    self.confirm_create();
                }
                KeyCode::Backspace if self.create_step == CreateStep::EnterName => {
                    self.create_name.pop();
                }
                KeyCode::Char(c) if self.create_step == CreateStep::EnterName => {
                    self.create_name.push(c);
                }
                _ => {}
            },
            Overlay::Git => match self.git_state {
                GitState::CommandList => match key.code {
                    KeyCode::Esc => self.close_overlay("Git cerrado"),
                    KeyCode::Up | KeyCode::Char('k') => self.move_git_cursor(-1),
                    KeyCode::Down | KeyCode::Char('j') => self.move_git_cursor(1),
                    KeyCode::Enter => self.run_git_command(),
                    _ => {}
                },
                GitState::Output => match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        self.git_state = GitState::CommandList;
                        self.status = String::from("Git: elige un comando");
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.git_output_scroll = self.git_output_scroll.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.git_output_scroll = (self.git_output_scroll + 1)
                            .min(self.git_output.len().saturating_sub(1));
                    }
                    _ => {}
                },
                GitState::CommitInput => match key.code {
                    KeyCode::Esc => {
                        self.git_state = GitState::CommandList;
                        self.git_commit_input.clear();
                        self.status = String::from("Commit cancelado");
                    }
                    KeyCode::Enter => self.run_git_commit(),
                    KeyCode::Backspace => {
                        self.git_commit_input.pop();
                    }
                    KeyCode::Char(c) => {
                        self.git_commit_input.push(c);
                    }
                    _ => {}
                },
            },
            Overlay::Rename => match key.code {
                KeyCode::Esc => self.close_overlay("Renombrar cancelado"),
                KeyCode::Enter => self.confirm_rename(),
                KeyCode::Backspace => {
                    self.rename_input.pop();
                }
                KeyCode::Char(c) => self.rename_input.push(c),
                _ => {}
            },
            Overlay::None => {}
        }

        Ok(())
    }

    fn toggle_help(&mut self) {
        if self.overlay == Overlay::Help {
            self.close_overlay("Ayuda cerrada");
        } else {
            self.overlay = Overlay::Help;
            self.help_section = HelpSection::Shortcuts;
            self.status = String::from("Ayuda abierta");
        }
    }

    /// Shows a blocking alert popup. Used for recoverable failures (permission
    /// denied, unreadable file, ...) that must never take the whole app down.
    pub fn show_alert(&mut self, message: impl Into<String>) {
        self.alert_message = message.into();
        self.status = self.alert_message.clone();
        self.overlay = Overlay::Alert;
    }

    fn close_overlay(&mut self, status: &str) {
        self.overlay = Overlay::None;
        self.status = String::from(status);
    }

    fn pan_mermaid(&mut self, dx: isize, dy: isize) {
        let max_x = self
            .mermaid_canvas
            .lines
            .iter()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        let max_y = self.mermaid_canvas.lines.len().saturating_sub(1);

        self.mermaid_canvas_x =
            ((self.mermaid_canvas_x as isize + dx).clamp(0, max_x as isize)) as usize;
        self.mermaid_canvas_y =
            ((self.mermaid_canvas_y as isize + dy).clamp(0, max_y as isize)) as usize;
    }

    fn cycle_mermaid_node(&mut self, forward: bool) {
        let n = self.mermaid_canvas.nodes.len();
        if n == 0 {
            return;
        }
        self.mermaid_selected_node = Some(match self.mermaid_selected_node {
            None => {
                if forward {
                    0
                } else {
                    n - 1
                }
            }
            Some(i) => {
                if forward {
                    (i + 1) % n
                } else if i == 0 {
                    n - 1
                } else {
                    i - 1
                }
            }
        });
        self.scroll_to_selected_node();
        if let Some(idx) = self.mermaid_selected_node {
            if let Some(node) = self.mermaid_canvas.nodes.get(idx) {
                self.status = if node.url.is_some() {
                    format!("Nodo: {} [Enter para abrir link]", node.label)
                } else {
                    format!("Nodo: {}", node.label)
                };
            }
        }
    }

    fn scroll_to_selected_node(&mut self) {
        let Some(idx) = self.mermaid_selected_node else {
            return;
        };
        let Some(node) = self.mermaid_canvas.nodes.get(idx) else {
            return;
        };
        // Scroll so the node is visible with a small margin
        let margin_x = 4usize;
        let margin_y = 2usize;
        if node.x < self.mermaid_canvas_x + margin_x {
            self.mermaid_canvas_x = node.x.saturating_sub(margin_x);
        }
        if node.y < self.mermaid_canvas_y + margin_y {
            self.mermaid_canvas_y = node.y.saturating_sub(margin_y);
        }
        // Rough right/bottom bound (assume ~80 cols, ~22 rows viewport)
        if node.x + node.width > self.mermaid_canvas_x + 72 {
            self.mermaid_canvas_x = node.x + node.width + margin_x;
        }
        if node.y + node.height > self.mermaid_canvas_y + 18 {
            self.mermaid_canvas_y = node.y + node.height + margin_y;
        }
    }

    fn open_selected_node_url(&mut self) -> Result<()> {
        let Some(idx) = self.mermaid_selected_node else {
            self.status = String::from("Ningún nodo seleccionado");
            return Ok(());
        };
        let Some(node) = self.mermaid_canvas.nodes.get(idx).cloned() else {
            return Ok(());
        };
        let Some(url) = node.url.clone() else {
            self.status = format!("El nodo '{}' no tiene link", node.label);
            return Ok(());
        };
        let opened = open_url_in_browser(&url)?;
        let copied = clipboard::set(&url, false);
        self.status = if opened && copied {
            format!("Link abierto y copiado: {url}")
        } else if opened {
            format!("Link abierto: {url}")
        } else {
            format!("Link: {url}")
        };
        Ok(())
    }

    fn toggle_focus(&mut self) {
        if self.focus == Focus::Preview && self.http.view.is_some() && !self.http.response_focus {
            self.http.response_focus = true;
            self.status = String::from("Focus: response");
            return;
        }
        self.http.response_focus = false;

        self.focus = match self.focus {
            Focus::Tree => Focus::Preview,
            Focus::Preview => Focus::Tree,
        };

        if self.fullscreen != FullscreenPanel::None {
            self.fullscreen = match self.focus {
                Focus::Tree => FullscreenPanel::Tree,
                Focus::Preview => FullscreenPanel::Preview,
            };
        }

        self.status = match self.focus {
            Focus::Tree => String::from("Focus: tree"),
            Focus::Preview => String::from("Focus: preview"),
        };
    }

    fn toggle_fullscreen(&mut self) {
        let target = match self.focus {
            Focus::Tree => FullscreenPanel::Tree,
            Focus::Preview => FullscreenPanel::Preview,
        };

        self.fullscreen = if self.fullscreen == target {
            FullscreenPanel::None
        } else {
            target
        };

        self.status = match self.fullscreen {
            FullscreenPanel::None => String::from("Pantalla completa desactivada"),
            FullscreenPanel::Tree => String::from("Pantalla completa: navegacion"),
            FullscreenPanel::Preview => String::from("Pantalla completa: preview"),
        };
    }

    fn set_split_level(&mut self, level: u8) {
        self.split_level = level.clamp(1, 5);
        self.status = format!("Separacion ajustada: {}", self.split_level);
    }

    fn selected_item_path(&self) -> Option<PathBuf> {
        self.items
            .get(self.selected_index)
            .map(|item| item.path.clone())
    }

    fn action_target_path(&self) -> Option<PathBuf> {
        if self.focus == Focus::Tree {
            self.selected_item_path()
        } else {
            self.current_file
                .clone()
                .or_else(|| self.selected_item_path())
        }
    }

    fn toggle_selection_mode(&mut self) {
        if self.selection.is_some() {
            self.exit_selection_mode();
            return;
        }

        if self.focus != Focus::Preview {
            self.status = String::from("Shift+Y funciona con foco en Preview");
            return;
        }

        if self.preview.lines.is_empty() {
            self.status = String::from("No hay contenido para seleccionar");
            return;
        }

        let line = self
            .preview_scroll
            .min(self.preview.lines.len().saturating_sub(1));
        let column = 0;
        let cursor = PreviewCursor { line, column };
        self.selection = Some(SelectionState {
            anchor: cursor,
            cursor,
            preferred_column: column,
            previous_fullscreen: self.fullscreen,
            anchored: false,
        });
        self.fullscreen = FullscreenPanel::Preview;
        self.status = String::from("Selection mode active");
    }

    fn edit_target_in_nano(&mut self) -> Result<()> {
        let Some(target) = self.action_target_path() else {
            self.status = String::from("No hay archivo para editar");
            return Ok(());
        };

        if target.is_dir() {
            self.status = String::from("Shift+E solo abre archivos");
            return Ok(());
        }

        self.pending_external_edit = Some(target);
        self.running = false;
        self.status = format!("Relanzando mdnav despues de {}", self.config.editor);
        Ok(())
    }

    pub fn restore_path_focus(&mut self, path: &std::path::Path) -> Result<()> {
        let mut current = path.parent().map(|parent| parent.to_path_buf());
        while let Some(dir) = current {
            if dir.starts_with(&self.root) {
                self.expanded_dirs.insert(dir.clone());
                current = dir.parent().map(|parent| parent.to_path_buf());
            } else {
                break;
            }
        }

        self.reload_items()?;

        if let Some(index) = self.items.iter().position(|item| item.path == path) {
            self.selected_index = index;
        }

        if path.is_file() {
            self.open_file(path.to_path_buf())?;
        } else {
            self.status = format!("Reabierto en {}", self.relative_label(path));
        }

        Ok(())
    }

    fn queue_cd_to_target_dir(&mut self) {
        let Some(target) = self.action_target_path() else {
            self.status = String::from("No hay item para preparar cd");
            return;
        };

        let dir = if target.is_dir() {
            target
        } else if let Some(parent) = target.parent() {
            parent.to_path_buf()
        } else {
            self.status = String::from("No se pudo resolver el directorio");
            return;
        };

        if self.pending_cd.as_ref() == Some(&dir) {
            self.quit();
            return;
        }

        let label = self.relative_label(&dir);
        self.pending_cd = Some(dir);
        self.status = format!("Shift+G de nuevo para salir en {label}");
    }

    fn relative_label(&self, path: &std::path::Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }

    fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() || self.focus != Focus::Tree {
            return;
        }

        let max_index = self.items.len().saturating_sub(1) as isize;
        let next = (self.selected_index as isize + delta).clamp(0, max_index) as usize;
        self.selected_index = next;

        if let Some(item) = self.items.get(self.selected_index) {
            self.status = item.relative.display().to_string();
        }
    }

    fn activate_selected(&mut self) -> Result<()> {
        let Some(item) = self.items.get(self.selected_index).cloned() else {
            return Ok(());
        };

        if item.is_bookmark && item.is_dir {
            self.root = item.path.clone();
            self.expanded_dirs.clear();
            self.expanded_dirs.insert(item.path.clone());
            self.reload_items()?;
            self.selected_index = 0;
            self.status = format!("Bookmark: {}", item.name);
            return Ok(());
        }

        if item.is_dir {
            if self.expanded_dirs.contains(&item.path) {
                self.expanded_dirs.remove(&item.path);
                self.status = format!("Colapsada {}", item.relative.display());
            } else {
                if let Err(err) = std::fs::read_dir(&item.path) {
                    self.show_alert(format!(
                        "No se puede abrir {}

{}",
                        item.path.display(),
                        err
                    ));
                    return Ok(());
                }
                self.expanded_dirs.insert(item.path.clone());
                self.status = format!("Expandida {}", item.relative.display());
            }
            self.reload_items()?;
        } else {
            self.open_file(item.path)?;
        }

        Ok(())
    }

    fn collapse_or_parent(&mut self) -> Result<()> {
        let Some(item) = self.items.get(self.selected_index).cloned() else {
            return Ok(());
        };

        if item.is_dir && self.expanded_dirs.contains(&item.path) {
            self.expanded_dirs.remove(&item.path);
            self.reload_items()?;
            self.status = format!("Colapsada {}", item.relative.display());
            return Ok(());
        }

        if let Some(parent) = parent_dir_if_within(&self.root, &item.path) {
            if let Some(index) = self
                .items
                .iter()
                .position(|candidate| candidate.path == parent)
            {
                self.selected_index = index;
                self.status = format!("Padre {}", self.items[index].relative.display());
                return Ok(());
            }
        }

        if self.focus == Focus::Tree {
            self.pending_go_up = true;
            self.status = String::from("Go up? ← de nuevo para subir un nivel");
        }

        Ok(())
    }

    fn go_up_root(&mut self) -> Result<()> {
        let Some(parent) = self.root.parent().map(|p| p.to_path_buf()) else {
            self.status = String::from("Ya estas en el directorio raiz");
            return Ok(());
        };
        self.root = parent.clone();
        self.expanded_dirs.clear();
        self.expanded_dirs.insert(parent);
        self.reload_items()?;
        self.selected_index = 0;
        self.status = format!("Subido a {}", self.root.display());
        Ok(())
    }

    fn scroll_preview(&mut self, delta: isize) {
        let max_scroll = self.preview.lines.len().saturating_sub(1) as isize;
        let next = (self.preview_scroll as isize + delta).clamp(0, max_scroll) as usize;
        self.preview_scroll = next;
    }

    fn copy_selected_text(&mut self) -> Result<()> {
        let Some(selection) = self.selection else {
            self.status = String::from("No text selected");
            return Ok(());
        };

        let (start, end) = if (selection.anchor.line, selection.anchor.column)
            <= (selection.cursor.line, selection.cursor.column)
        {
            (selection.anchor, selection.cursor)
        } else {
            (selection.cursor, selection.anchor)
        };

        if start == end {
            self.status = String::from("No text selected");
            return Ok(());
        }

        let mut text = String::new();
        for line_idx in start.line..=end.line {
            let Some(line) = self.preview.lines.get(line_idx) else {
                continue;
            };
            let chars: Vec<char> = line.text.chars().collect();
            let col_start = if line_idx == start.line {
                start.column.min(chars.len())
            } else {
                0
            };
            let col_end = if line_idx == end.line {
                end.column.min(chars.len())
            } else {
                chars.len()
            };
            if line_idx > start.line {
                text.push('\n');
            }
            text.extend(&chars[col_start..col_end]);
        }

        let copied = clipboard::set(&text, false);
        if let Some(s) = self.selection.as_mut() {
            s.anchored = false;
            s.anchor = s.cursor;
        }
        self.status = if copied {
            format!(
                "Text copied! ({} chars)  y=new selection  Esc=exit",
                text.chars().count()
            )
        } else {
            String::from("Clipboard copy failed")
        };
        Ok(())
    }

    fn copy_path_to_clipboard(&mut self) -> Result<()> {
        let Some(target) = self.action_target_path() else {
            self.status = String::from("No hay archivo seleccionado");
            return Ok(());
        };
        let path_str = target.display().to_string();
        let copied = clipboard::set(&path_str, false);
        self.status = if copied {
            format!("Path copied: {path_str}")
        } else {
            String::from("Path copy failed")
        };
        Ok(())
    }

    fn exit_selection_mode(&mut self) {
        if let Some(selection) = self.selection.take() {
            self.fullscreen = selection.previous_fullscreen;
            self.status = String::from("Selection closed");
        }
    }

    fn move_selection_cursor(&mut self, dx: isize, dy: isize, extend: bool) {
        let Some(mut selection) = self.selection else {
            return;
        };

        let mut line = selection.cursor.line as isize + dy;
        line = line.clamp(0, self.preview.lines.len().saturating_sub(1) as isize);
        let line = line as usize;

        let line_len = self.preview_line_len(line);
        let column = if dy != 0 {
            selection.preferred_column.min(line_len)
        } else {
            (selection.cursor.column as isize + dx).clamp(0, line_len as isize) as usize
        };

        selection.cursor = PreviewCursor { line, column };
        selection.preferred_column = column;

        if !extend {
            selection.anchor = selection.cursor;
        }

        self.selection = Some(selection);
        self.ensure_selection_visible();
        self.status = if self.has_selected_text() {
            String::from("Selection extended")
        } else {
            String::from("Selection cursor")
        };
    }

    fn ensure_selection_visible(&mut self) {
        let Some(selection) = self.selection else {
            return;
        };

        let line = selection.cursor.line;
        if line < self.preview_scroll {
            self.preview_scroll = line;
        } else {
            let bottom_margin = 12usize;
            if line >= self.preview_scroll.saturating_add(bottom_margin) {
                self.preview_scroll = line.saturating_sub(bottom_margin.saturating_sub(1));
            }
        }
    }

    fn preview_line_len(&self, line: usize) -> usize {
        self.preview
            .lines
            .get(line)
            .map(|preview_line| preview_line.text.chars().count())
            .unwrap_or(0)
    }

    fn has_selected_text(&self) -> bool {
        self.selection
            .map(|selection| selection.anchor != selection.cursor)
            .unwrap_or(false)
    }

    fn reload_items(&mut self) -> Result<()> {
        let selected_path = self
            .items
            .get(self.selected_index)
            .map(|item| item.path.clone());
        let mut items = collect_markdown_tree(
            &self.root,
            &self.expanded_dirs,
            self.config.only_mds,
            &self.config.tree_sort,
        )?;
        inject_bookmarks(&mut items, &self.config);
        self.items = items;

        if let Some(path) = selected_path {
            if let Some(index) = self.items.iter().position(|item| item.path == path) {
                self.selected_index = index;
            } else {
                self.selected_index = 0;
            }
        }

        self.tree_sig = compute_tree_sig(&self.root, &self.expanded_dirs);
        self.rebuild_tree_info_cache();
        self.refresh_git_status_cache();
        Ok(())
    }

    fn toggle_bookmark(&mut self) -> Result<()> {
        let Some(target) = self.action_target_path() else {
            self.status = String::from("No hay item para marcar como bookmark");
            return Ok(());
        };

        if !target.is_dir() {
            self.status = String::from("Solo se pueden marcar carpetas como bookmark");
            return Ok(());
        }
        let path_str = target.display().to_string();
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path_str.clone());

        if let Some(pos) = self.config.bookmarks.iter().position(|b| b == &path_str) {
            self.config.bookmarks.remove(pos);
            self.status = format!("Bookmark eliminado: {name}");
        } else {
            self.config.bookmarks.push(path_str);
            self.status = format!("Bookmark agregado: {name}");
        }

        self.config.save()?;
        self.reload_items()?;
        Ok(())
    }

    fn toggle_show_bookmarks(&mut self) -> Result<()> {
        self.config.show_bookmarks = !self.config.show_bookmarks;
        self.config.save()?;
        self.reload_items()?;
        self.status = format!(
            "Bookmarks: {}",
            if self.config.show_bookmarks {
                "visible"
            } else {
                "ocultos"
            }
        );
        Ok(())
    }

    fn open_marks(&mut self) {
        self.marks_query.clear();
        self.marks_cursor = 0;
        self.overlay = Overlay::Marks;
        self.update_marks_results();
        self.status = if self.marks_results.is_empty() {
            String::from("Marks: no hay bookmarks guardados")
        } else {
            String::from("Marks: escribe para filtrar bookmarks")
        };
    }

    fn update_marks_results(&mut self) {
        let query = self.marks_query.to_lowercase();
        self.marks_results = self
            .config
            .bookmarks
            .iter()
            .filter_map(|bookmark| {
                let path = PathBuf::from(bookmark);
                let label = path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| bookmark.clone());
                let haystack = format!("{label} {bookmark}").to_lowercase();
                (query.is_empty() || haystack.contains(&query))
                    .then_some(BookmarkResult { path, label })
            })
            .collect();
        if self.marks_cursor >= self.marks_results.len() {
            self.marks_cursor = self.marks_results.len().saturating_sub(1);
        }
        self.status = format!(
            "Marks: \"{}\" - {} bookmark(s)",
            self.marks_query,
            self.marks_results.len()
        );
    }

    fn move_marks_cursor(&mut self, delta: isize) {
        let n = self.marks_results.len();
        if n == 0 {
            return;
        }
        self.marks_cursor = ((self.marks_cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }

    fn open_mark(&mut self) -> Result<()> {
        let Some(mark) = self.marks_results.get(self.marks_cursor).cloned() else {
            return Ok(());
        };

        if !mark.path.is_dir() {
            self.status = format!("Mark no existe: {}", mark.path.display());
            return Ok(());
        }

        self.root = mark.path.clone();
        self.expanded_dirs.clear();
        self.expanded_dirs.insert(self.root.clone());
        self.selected_index = 0;
        self.current_file = None;
        self.preview = PreviewDocument::default();
        self.http.view = None;
        self.preview_scroll = 0;
        self.reload_items()?;
        if let Some(index) = self.items.iter().position(|item| !item.is_dir) {
            self.selected_index = index;
            let path = self.items[index].path.clone();
            self.open_file(path)?;
        }
        self.overlay = Overlay::None;
        self.status = format!("Mark abierto: {}", mark.label);
        Ok(())
    }

    fn close_marks(&mut self) {
        self.marks_query.clear();
        self.marks_results.clear();
        self.marks_cursor = 0;
        self.overlay = Overlay::None;
        self.status = String::from("Marks cerrado");
    }

    fn toggle_tree_info(&mut self) -> Result<()> {
        self.config.tree_info = self.config.tree_info.next();
        self.config.save()?;
        self.rebuild_tree_info_cache();
        self.status = format!(
            "Tree info: {}",
            match self.config.tree_info {
                TreeInfoMode::Off => "off",
                TreeInfoMode::Size => "tamaño",
                TreeInfoMode::Lines => "líneas",
            }
        );
        Ok(())
    }

    fn toggle_tree_sort(&mut self) -> Result<()> {
        self.config.tree_sort = self.config.tree_sort.next();
        self.config.save()?;
        self.reload_items()?;
        self.status = format!(
            "Tree sort: {}",
            match self.config.tree_sort {
                TreeSortMode::Name => "nombre",
                TreeSortMode::Modified => "fecha",
                TreeSortMode::Size => "tamaño",
            }
        );
        Ok(())
    }

    fn rebuild_tree_info_cache(&mut self) {
        self.tree_info_cache.clear();
        if self.config.tree_info == TreeInfoMode::Off {
            return;
        }
        let paths: Vec<PathBuf> = self
            .items
            .iter()
            .filter(|item| !item.is_dir)
            .map(|item| item.path.clone())
            .collect();
        for path in paths {
            let info = match self.config.tree_info {
                TreeInfoMode::Off => continue,
                TreeInfoMode::Size => fs::metadata(&path).ok().map(|m| format_file_size(m.len())),
                TreeInfoMode::Lines => {
                    if is_image_path(&path) {
                        None
                    } else {
                        count_lines_cached(&path, &mut self.line_count_cache)
                            .map(|n| format!("{}L", n))
                    }
                }
            };
            if let Some(s) = info {
                self.tree_info_cache.insert(path, s);
            }
        }
    }

    pub fn git_status_for_item(&self, item: &DocItem) -> Option<GitStatusKind> {
        if !self.config.show_git_status {
            return None;
        }

        if item.is_bookmark {
            return None;
        }

        if !item.is_dir {
            return self.git_status_cache.get(&item.path).copied();
        }

        self.git_status_cache
            .iter()
            .filter(|(path, _)| path.starts_with(&item.path))
            .map(|(_, status)| *status)
            .max_by_key(|status| status.priority())
    }

    pub fn current_file_breadcrumb(&self) -> Option<String> {
        let path = self.current_file.as_ref()?;
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        Some(relative.display().to_string().replace('\\', " / "))
    }

    pub fn current_file_metadata(&self) -> Option<String> {
        let path = self.current_file.as_ref()?;
        let metadata = std::fs::metadata(path).ok();
        let size = metadata
            .as_ref()
            .map(|metadata| format_file_size(metadata.len()));
        let lines = self.preview.lines.len();
        let git = self
            .items
            .iter()
            .find(|item| &item.path == path)
            .and_then(|item| self.git_status_for_item(item))
            .map(git_status_label);

        let mut parts = Vec::new();
        if !self.preview.binary {
            parts.push(format!("{lines} lines"));
        }
        if lines > 0 && !self.preview.binary {
            let current_line = self.preview_scroll.min(lines.saturating_sub(1)) + 1;
            let percent = ((current_line * 100) / lines).clamp(1, 100);
            parts.push(format!("line {current_line}/{lines}"));
            parts.push(format!("{percent}%"));
        }
        if let Some(size) = size {
            parts.push(size);
        }
        if let Some(git) = git {
            parts.push(git.to_string());
        }
        Some(parts.join(" · "))
    }

    fn refresh_git_status_cache(&mut self) {
        self.git_status_cache.clear();
        if !self.git_available || !self.config.show_git_status {
            return;
        }

        let Ok(output) = Command::new("git")
            .args([
                "-c",
                "core.quotePath=false",
                "status",
                "--porcelain=v1",
                "--ignored",
            ])
            .current_dir(&self.root)
            .output()
        else {
            return;
        };

        if !output.status.success() {
            return;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let Some((path, status)) = parse_git_status_line(line) else {
                continue;
            };
            let full_path = self.root.join(path);
            self.git_status_cache
                .entry(full_path)
                .and_modify(|current| {
                    if status.priority() > current.priority() {
                        *current = status;
                    }
                })
                .or_insert(status);
        }
    }

    fn toggle_git_status_visual(&mut self) -> Result<()> {
        self.config.show_git_status = !self.config.show_git_status;
        self.config.save()?;
        self.refresh_git_status_cache();
        self.status = format!(
            "Git status visual: {}",
            if self.config.show_git_status {
                "on"
            } else {
                "off"
            }
        );
        Ok(())
    }

    pub fn check_external_changes(&mut self) -> Result<()> {
        if let Some(path) = self.current_file.clone() {
            let new_mtime = get_file_mtime(&path);
            if new_mtime != self.file_mtime {
                self.file_mtime = new_mtime;
                if self.studio.active {
                    let clean = !self.studio.dirty && !self.studio.nav.editing;
                    let same = self
                        .studio
                        .draft
                        .as_ref()
                        .map(|draft| draft.path == path)
                        .unwrap_or(false);
                    if clean && same {
                        match studio::load_draft(&path) {
                            Ok(draft) => {
                                self.studio.draft = Some(draft);
                                self.studio.load_error = None;
                            }
                            Err(err) => self.studio.load_error = Some(format!("{err:#}")),
                        }
                    }
                    self.refresh_http_view();
                } else {
                    self.preview = load_preview(&path)?;
                    self.refresh_http_view();
                }
            }
        }

        let new_sig = compute_tree_sig(&self.root, &self.expanded_dirs);
        if new_sig != self.tree_sig {
            self.tree_sig = new_sig;
            self.reload_items()?;
        }

        Ok(())
    }

    fn toggle_language(&mut self) -> Result<()> {
        self.config.language = if self.config.language == "en" {
            String::from("es")
        } else {
            String::from("en")
        };
        let path = self.config.save()?;
        let display_path = config_path().unwrap_or(path);
        self.status = format!(
            "Language: {} | {}",
            self.config.language,
            display_path.display()
        );
        Ok(())
    }

    fn toggle_editor(&mut self) -> Result<()> {
        self.config.editor = if self.config.editor == "vim" {
            String::from("nano")
        } else {
            String::from("vim")
        };
        let path = self.config.save()?;
        let display_path = config_path().unwrap_or(path);
        self.status = format!(
            "Editor: {} | {}",
            self.config.editor,
            display_path.display()
        );
        Ok(())
    }

    fn toggle_only_mds(&mut self) -> Result<()> {
        self.config.only_mds = !self.config.only_mds;
        let path = self.config.save()?;
        self.reload_items()?;

        if let Some(current) = &self.current_file {
            if !self.items.iter().any(|item| &item.path == current) {
                self.current_file = None;
                self.preview = PreviewDocument::default();
                self.http.view = None;
                self.preview_scroll = 0;
            }
        }

        let display_path = config_path().unwrap_or(path);
        self.status = format!(
            "Only Mds: {} | {}",
            if self.config.only_mds { "on" } else { "off" },
            display_path.display()
        );
        Ok(())
    }

    fn open_file(&mut self, path: PathBuf) -> Result<()> {
        // A KeePass database is binary and encrypted: it never goes through
        // the preview, it opens its own studio.
        if is_keepass_file(&path) {
            self.open_kp(&path);
            return Ok(());
        }
        self.json_viewer_active = false;
        self.status = format!("Opening {}...", self.relative_label(&path));
        self.preview = load_preview(&path)?;
        self.preview_scroll = 0;
        self.file_mtime = get_file_mtime(&path);
        self.current_file = Some(path.clone());
        self.active_find_query.clear();
        self.overlay = Overlay::None;
        self.mermaid_selected_index = 0;
        self.mermaid_output_selected_index = 0;
        self.mermaid_active_index = 0;
        self.mermaid_canvas = MermaidCanvas::default();
        self.mermaid_canvas_x = 0;
        self.mermaid_canvas_y = 0;
        self.mermaid_selected_node = None;
        self.web_link_popup = None;
        self.preview_link_cursor = None;
        self.http.response_focus = false;
        self.http.response_scroll = 0;
        self.refresh_http_view();
        self.config.record_recent_file(&path.display().to_string());
        let _ = self.config.save();
        if let Some(status) = self.http_open_status(&path) {
            self.status = status;
            return Ok(());
        }
        let link_hint = self
            .preview
            .links
            .first()
            .map(|link| {
                let resolution = if link.resolved.is_some() {
                    "ok"
                } else {
                    "externo"
                };
                format!(
                    " | primer link: {} -> {} ({resolution})",
                    link.label, link.raw_target
                )
            })
            .unwrap_or_default();
        self.status = format!(
            "{} | links: {} | mermaid: {}{}",
            path.strip_prefix(&self.root).unwrap_or(&path).display(),
            self.preview.links.len(),
            self.preview.mermaid_blocks,
            link_hint
        );
        Ok(())
    }

    fn toggle_json_viewer(&mut self) -> Result<()> {
        if self.json_viewer_active {
            self.json_viewer_active = false;
            self.status = String::from("JSON Viewer cerrado");
            return Ok(());
        }

        let is_json = |path: &Path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        };
        let path = self
            .current_file
            .as_ref()
            .filter(|path| is_json(path))
            .cloned()
            .or_else(|| {
                self.items
                    .get(self.selected_index)
                    .filter(|item| !item.is_dir && is_json(&item.path))
                    .map(|item| item.path.clone())
            });
        if let Some(path) = path {
            if self.current_file.as_ref() != Some(&path) {
                self.open_file(path.clone())?;
            }
            self.json_viewer_raw = fs::read_to_string(&path)
                .with_context(|| format!("No se pudo leer {}", path.display()))?;
        } else {
            self.json_viewer_raw.clear();
        }
        self.json_viewer_pretty.clear();
        self.json_viewer_error = None;
        self.json_viewer_processed = false;
        self.json_confirm_clear = false;
        self.preview_scroll = 0;
        self.focus = Focus::Tree;
        self.json_viewer_active = true;
        self.status =
            String::from("Pega JSON y pulsa Tab para procesar | Shift+0 vista limpia | Esc cierra");
        Ok(())
    }

    fn process_json_viewer(&mut self) {
        match serde_json::from_str::<serde_json::Value>(&self.json_viewer_raw) {
            Ok(value) => match serde_json::to_string_pretty(&value) {
                Ok(pretty) => {
                    self.json_viewer_pretty = pretty;
                    self.json_viewer_error = None;
                    self.json_viewer_processed = true;
                    self.status = String::from("JSON procesado");
                }
                Err(error) => {
                    self.json_viewer_error = Some(error.to_string());
                    self.json_viewer_processed = true;
                }
            },
            Err(error) => {
                self.json_viewer_error = Some(error.to_string());
                self.json_viewer_processed = true;
                self.status = String::from("JSON invalido; revisa el texto de entrada");
            }
        }
    }

    fn open_mermaid_flow(&mut self) -> Result<()> {
        match self.preview.mermaid_diagrams.len() {
            0 => {
                self.status = String::from("No hay Mermaid en el documento actual");
            }
            1 => {
                self.mermaid_active_index = 0;
                self.mermaid_output_selected_index = 0;
                self.overlay = Overlay::MermaidOutput;
                self.status = String::from("Elegi salida Mermaid");
            }
            _ => {
                self.overlay = Overlay::MermaidSelect;
                self.mermaid_selected_index = 0;
                self.status = String::from("Selecciona un Mermaid para abrir");
            }
        }

        Ok(())
    }

    fn open_mermaid_output(&mut self, index: usize, mode: MermaidOutputMode) -> Result<()> {
        let Some(diagram) = self.preview.mermaid_diagrams.get(index).cloned() else {
            return Ok(());
        };

        match mode {
            MermaidOutputMode::Terminal => {
                self.mermaid_canvas = mermaid_terminal_canvas(&diagram);
                self.mermaid_canvas_x = 0;
                self.mermaid_canvas_y = 0;
                self.mermaid_selected_node = None;
                self.overlay = Overlay::MermaidTerminalView;
                self.status = format!("Vista terminal Mermaid: {}", diagram.title);
            }
            MermaidOutputMode::Html => {
                let html_path = write_mermaid_temp_file(&diagram)?;
                let opened = open_in_browser(&html_path)?;
                self.overlay = Overlay::None;
                self.status = if opened {
                    format!("Mermaid abierto en navegador: {}", diagram.title)
                } else {
                    format!("Mermaid generado en: {}", html_path.display())
                };
            }
            MermaidOutputMode::Web => {
                let share_url = crate::share::publish_share(
                    "mermaid",
                    &diagram.source,
                    Some(&diagram.title),
                    None,
                    None,
                )?;
                let opened = open_url_in_browser(&share_url)?;
                let copied = clipboard::set(&share_url, false);
                self.web_link_popup = Some(share_url.clone());
                self.overlay = Overlay::WebLink;
                self.status = if copied && opened {
                    String::from("Link web abierto y copiado")
                } else if copied {
                    String::from("Link web copiado")
                } else if opened {
                    format!("Link web abierto: {share_url}")
                } else {
                    format!("Link web Mermaid: {share_url}")
                };
            }
        }
        Ok(())
    }

    fn move_link_cursor(&mut self, delta: isize) {
        let n = self.preview.links.len();
        if n == 0 {
            self.status = String::from("No hay links en este archivo");
            return;
        }
        self.preview_link_cursor = Some(match self.preview_link_cursor {
            None => {
                if delta > 0 {
                    0
                } else {
                    n - 1
                }
            }
            Some(i) => ((i as isize + delta).rem_euclid(n as isize)) as usize,
        });
        if let Some(idx) = self.preview_link_cursor {
            if let Some(link) = self.preview.links.get(idx) {
                self.preview_scroll = link.line_index;
                let kind = if link.resolved.is_some() {
                    "interno"
                } else {
                    "externo"
                };
                self.status = format!(
                    "Link {}/{}: {} → {} ({kind})  Enter=abrir",
                    idx + 1,
                    n,
                    link.label,
                    link.raw_target
                );
            }
        }
    }

    /// Enter: opens the selected item or, when it is a PDF, an image or the
    /// like already described in the preview, hands it to the system.
    fn enter_selected(&mut self) -> Result<()> {
        let shown = self.current_file.clone().filter(|path| {
            self.preview.binary
                && opens_externally(path)
                && self.selected_item_path().as_ref() == Some(path)
        });
        let Some(path) = shown else {
            return self.activate_selected();
        };
        self.status = if open_in_browser(&path)? {
            format!("Abriendo {}...", self.relative_label(&path))
        } else {
            String::from("No hay un entorno grafico para abrirlo")
        };
        Ok(())
    }

    fn follow_active_link(&mut self) -> Result<()> {
        let Some(idx) = self.preview_link_cursor else {
            return self.enter_selected();
        };
        let Some(link) = self.preview.links.get(idx).cloned() else {
            return Ok(());
        };

        if let Some(resolved) = link.resolved {
            let mut current = resolved.parent().map(|p| p.to_path_buf());
            while let Some(dir) = current {
                if dir.starts_with(&self.root) {
                    self.expanded_dirs.insert(dir.clone());
                    current = dir.parent().map(|p| p.to_path_buf());
                } else {
                    break;
                }
            }
            self.reload_items()?;
            if let Some(index) = self.items.iter().position(|item| item.path == resolved) {
                self.selected_index = index;
            }
            self.open_file(resolved)?;
        } else {
            open_url_in_browser(&link.raw_target)?;
            self.status = format!("Link externo abierto: {}", link.raw_target);
        }
        Ok(())
    }

    fn open_toc(&mut self) {
        use crate::markdown::PreviewLineKind;
        self.toc_entries = self
            .preview
            .lines
            .iter()
            .enumerate()
            .filter_map(|(i, line)| {
                if let PreviewLineKind::Heading(_) = line.kind {
                    Some((i, line.text.clone()))
                } else {
                    None
                }
            })
            .collect();

        if self.toc_entries.is_empty() {
            self.status = String::from("No hay headings en este archivo");
            return;
        }
        self.toc_cursor = 0;
        self.overlay = Overlay::Toc;
        self.status = format!("{} headings encontrados", self.toc_entries.len());
    }

    fn jump_to_toc_entry(&mut self) {
        if let Some(&(line_index, _)) = self.toc_entries.get(self.toc_cursor) {
            self.preview_scroll = line_index;
            self.focus = Focus::Preview;
        }
        self.close_overlay("TOC: saltando a heading");
    }

    fn open_search(&mut self) {
        self.search_query.clear();
        self.search_results.clear();
        self.search_cursor = 0;
        self.overlay = Overlay::Search;
        self.status = String::from("Buscar: escribe para filtrar");
    }

    // ── Command Palette ───────────────────────────────────────────────────────

    fn open_command_palette(&mut self) {
        self.palette_query.clear();
        self.palette_cursor = 0;
        self.palette_show_all = false;
        self.overlay = Overlay::CommandPalette;
        self.status = String::from("Palette: escribe para filtrar");
    }

    /// Every palette command, sorted alphabetically by name.
    pub fn palette_commands(&self) -> Vec<(&'static str, &'static str)> {
        let mut commands: Vec<(&'static str, &'static str)> = vec![
            ("bookmark", "marcar/desmarcar bookmark  (Shift+B)"),
            ("bookmarks", "mostrar/ocultar bookmarks"),
            ("@commands", "ver la lista completa de comandos"),
            ("@http", "abrir el estudio HTTP"),
            ("@jsonviewer", "abrir JSON Viewer"),
            ("@kp", "abrir una base KeePass (.kdbx)"),
            ("@notes", "escribir una nota nueva o buscar una"),
            ("@sql", "abrir el estudio SQL"),
            ("copy", "copiar archivo a otro directorio"),
            (
                "copypath",
                "copiar ruta del item seleccionado  (Ctrl+Shift+C)",
            ),
            ("create", "crear carpeta o archivo"),
            ("delete", "eliminar archivo o carpeta  (Shift+X)"),
            ("edit", "abrir editor sobre el archivo  (Shift+E)"),
            ("files", "buscar archivo en el arbol"),
            ("find", "buscar texto en el archivo actual"),
            ("fullscreen", "pantalla completa del panel  (Shift+0)"),
            ("git", "ejecutar comandos git"),
            ("gitinfo", "mostrar/ocultar info Git en el arbol"),
            ("goto", "cd pendiente al directorio  (Shift+G)"),
            ("grep", "buscar texto en archivos visibles"),
            ("marks", "abrir bookmarks guardados"),
            ("mermaid", "acciones Mermaid  (Shift+M)"),
            ("move", "mover archivo o carpeta a otro directorio"),
            ("q", "salir de mdnav"),
            ("recent", "abrir archivos recientes"),
            ("rename", "renombrar archivo o carpeta  (Shift+R)"),
            ("select", "activar cursor de seleccion  (Shift+Y)"),
            ("sort", "ordenar arbol: nombre / fecha / tamaño"),
            ("split1", "proporcion paneles 1  (Shift+1)"),
            ("split2", "proporcion paneles 2  (Shift+2)"),
            ("split3", "proporcion paneles 3  (Shift+3)"),
            ("split4", "proporcion paneles 4  (Shift+4)"),
            ("split5", "proporcion paneles 5  (Shift+5)"),
            ("toc", "tabla de contenidos  (Shift+T)"),
            ("treeinfo", "info en arbol: tamaño / lineas / off"),
            ("undo", "deshacer la ultima operacion de archivo  (u)"),
        ];
        commands.sort_by_key(|(name, _)| *name);
        commands
    }

    pub fn palette_command_groups(&self) -> Vec<(&'static str, Vec<(&'static str, &'static str)>)> {
        vec![
            (
                "Navegacion",
                vec![
                    ("files", "buscar archivo en el arbol"),
                    ("goto", "cd pendiente al directorio  (Shift+G)"),
                    ("recent", "abrir archivos recientes"),
                    ("marks", "abrir bookmarks guardados"),
                    ("toc", "tabla de contenidos  (Shift+T)"),
                    ("q", "salir de mdnav"),
                ],
            ),
            (
                "Busqueda",
                vec![
                    ("find", "buscar texto en el archivo actual"),
                    ("grep", "buscar texto en archivos visibles"),
                    ("@commands", "ver la lista completa de comandos"),
                ],
            ),
            (
                "Archivos",
                vec![
                    ("create", "crear carpeta o archivo"),
                    ("edit", "abrir editor sobre el archivo  (Shift+E)"),
                    ("rename", "renombrar archivo o carpeta  (Shift+R)"),
                    ("move", "mover archivo o carpeta a otro directorio"),
                    ("copy", "copiar archivo a otro directorio"),
                    (
                        "copypath",
                        "copiar ruta del item seleccionado  (Ctrl+Shift+C)",
                    ),
                    ("delete", "eliminar archivo o carpeta  (Shift+X)"),
                    ("undo", "deshacer la ultima operacion de archivo  (u)"),
                ],
            ),
            (
                "Preview",
                vec![
                    ("select", "activar cursor de seleccion  (Shift+Y)"),
                    ("mermaid", "acciones Mermaid  (Shift+M)"),
                    ("@jsonviewer", "abrir JSON Viewer"),
                    ("fullscreen", "pantalla completa del panel  (Shift+0)"),
                    ("split1", "proporcion paneles 1  (Shift+1)"),
                    ("split2", "proporcion paneles 2  (Shift+2)"),
                    ("split3", "proporcion paneles 3  (Shift+3)"),
                    ("split4", "proporcion paneles 4  (Shift+4)"),
                    ("split5", "proporcion paneles 5  (Shift+5)"),
                ],
            ),
            (
                "Arbol",
                vec![
                    ("bookmark", "marcar/desmarcar bookmark  (Shift+B)"),
                    ("bookmarks", "mostrar/ocultar bookmarks"),
                    ("sort", "ordenar arbol: nombre / fecha / tamano"),
                    ("treeinfo", "info en arbol: tamano / lineas / off"),
                    ("gitinfo", "mostrar/ocultar info Git en el arbol"),
                ],
            ),
            ("Git", vec![("git", "ejecutar comandos git")]),
            ("HTTP", vec![("@http", "abrir el estudio HTTP")]),
            ("SQL", vec![("@sql", "abrir el estudio SQL")]),
            ("KeePass", vec![("@kp", "abrir una base KeePass (.kdbx)")]),
            (
                "Notas",
                vec![("@notes", "escribir una nota nueva o buscar una")],
            ),
        ]
    }

    fn palette_catalog_commands(&self) -> Vec<(&'static str, &'static str)> {
        self.palette_command_groups()
            .into_iter()
            .flat_map(|(_, commands)| commands)
            .collect()
    }

    fn palette_recent_commands(&self) -> Vec<(&'static str, &'static str)> {
        let commands = self.palette_commands();
        self.config
            .recent_commands
            .iter()
            .filter_map(|recent| {
                commands
                    .iter()
                    .copied()
                    .find(|(name, _)| *name == recent.as_str())
            })
            .collect()
    }

    pub fn palette_filtered(&self) -> Vec<(&'static str, &'static str)> {
        if self.palette_show_all {
            return self.palette_catalog_commands();
        }

        if let Some(pick_env) = studio::http_palette_action(&self.palette_query) {
            let description = if pick_env {
                "abrir el estudio en el editor de environments"
            } else {
                "abrir el estudio HTTP"
            };
            return vec![("@http", description)];
        }

        let q = self.palette_query.to_lowercase();
        if q.is_empty() {
            return self.palette_recent_commands();
        }

        if "@commands".starts_with(q.as_str()) {
            return vec![("@commands", "ver la lista completa de comandos")];
        }

        let commands = self.palette_commands();
        let recent_matches = self
            .palette_recent_commands()
            .into_iter()
            .filter(|(name, desc)| {
                name.starts_with(q.as_str())
                    || desc.contains(q.as_str())
                    || palette_aliases(name)
                        .iter()
                        .any(|alias| alias.contains(q.as_str()))
            });
        let other_matches = commands.into_iter().filter(|(name, desc)| {
            name.starts_with(q.as_str())
                || desc.contains(q.as_str())
                || palette_aliases(name)
                    .iter()
                    .any(|alias| alias.contains(q.as_str()))
        });
        let mut matches = Vec::new();
        for command in recent_matches.chain(other_matches) {
            if !matches.iter().any(|(name, _)| name == &command.0) {
                matches.push(command);
            }
        }

        let prefix_matches = matches
            .iter()
            .copied()
            .filter(|(name, _)| name.starts_with(q.as_str()))
            .take(7)
            .collect::<Vec<_>>();

        if !prefix_matches.is_empty() {
            return prefix_matches;
        }

        matches.into_iter().take(1).collect()
    }

    fn update_palette_cursor(&mut self) {
        self.palette_show_all = self.palette_query == "@commands";
        let n = self.palette_filtered().len();
        if self.palette_cursor >= n && n > 0 {
            self.palette_cursor = n - 1;
        } else if n <= 1 {
            self.palette_cursor = 0;
        }
    }

    fn move_palette_cursor(&mut self, delta: isize) {
        let n = self.palette_filtered().len();
        if n == 0 {
            return;
        }
        self.palette_cursor =
            ((self.palette_cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }

    /// Runs the selected command. Returns true when the palette should stay
    /// open (only `@commands`, which switches to the full catalogue).
    fn confirm_palette_command(&mut self) -> Result<bool> {
        let filtered = self.palette_filtered();
        let Some(&(name, _)) = filtered.get(self.palette_cursor) else {
            return Ok(false);
        };

        if name == "@commands" {
            self.palette_show_all = true;
            self.palette_query = String::from("@commands");
            self.palette_cursor = 0;
            self.status = String::from("Palette: lista completa");
            return Ok(true);
        }

        if let Some(pick_env) = studio::http_palette_action(&self.palette_query) {
            self.config.record_recent_command("@http");
            self.config.save()?;
            self.overlay = Overlay::None;
            self.open_http_studio(pick_env)?;
            return Ok(false);
        }

        self.config.record_recent_command(name);
        self.config.save()?;

        match name {
            "q" => {
                self.overlay = Overlay::None;
                self.quit();
            }
            "recent" => self.open_recent_files(),
            "files" => self.open_search(),
            "find" => self.open_find(),
            "grep" => self.open_grep(),
            "marks" => self.open_marks(),
            "create" => self.open_create(),
            "git" => self.open_git(),
            "@http" => self.open_http_studio(false)?,
            "@jsonviewer" => self.toggle_json_viewer()?,
            "@sql" => self.open_sql_studio()?,
            "@kp" => self.open_kp_studio(),
            "@notes" => self.open_notes()?,
            "select" => self.toggle_selection_mode(),
            "edit" => self.edit_target_in_nano()?,
            "rename" => self.open_rename()?,
            "move" => self.open_dest_picker(FileOpKind::Move),
            "copy" => self.open_dest_picker(FileOpKind::Copy),
            "copypath" => self.copy_path_to_clipboard()?,
            "goto" => self.queue_cd_to_target_dir(),
            "toc" => self.open_toc(),
            "mermaid" => self.open_mermaid_flow()?,
            "fullscreen" => self.toggle_fullscreen(),
            "delete" => self.request_delete()?,
            "bookmark" => self.toggle_bookmark()?,
            "bookmarks" => self.toggle_show_bookmarks()?,
            "gitinfo" => self.toggle_git_status_visual()?,
            "split1" => self.set_split_level(1),
            "split2" => self.set_split_level(2),
            "split3" => self.set_split_level(3),
            "split4" => self.set_split_level(4),
            "split5" => self.set_split_level(5),
            "sort" => self.toggle_tree_sort()?,
            "treeinfo" => self.toggle_tree_info()?,
            "undo" => self.undo_last_operation()?,
            _ => {}
        }
        Ok(false)
    }

    // ── Find in file ──────────────────────────────────────────────────────────

    fn open_find(&mut self) {
        self.find_query = self.active_find_query.clone();
        self.find_results.clear();
        self.find_cursor = 0;
        self.overlay = Overlay::Find;
        self.status = String::from("Find: escribe para buscar en el archivo");
        self.update_find_results();
    }

    fn update_find_results(&mut self) {
        let q = self.find_query.to_lowercase();
        if q.is_empty() {
            self.find_results.clear();
            self.active_find_query.clear();
        } else {
            self.find_results = self
                .preview
                .lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.text.to_lowercase().contains(&q))
                .map(|(i, _)| i)
                .collect();
        }
        self.find_cursor = 0;
        self.status = format!(
            "Find: \"{}\" — {} resultado(s)",
            self.find_query,
            self.find_results.len()
        );
    }

    fn move_find_cursor(&mut self, delta: isize) {
        let n = self.find_results.len();
        if n == 0 {
            return;
        }
        self.find_cursor = ((self.find_cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }

    fn confirm_find(&mut self) {
        if let Some(&line_index) = self.find_results.get(self.find_cursor) {
            self.preview_scroll = line_index;
            self.focus = Focus::Preview;
            self.active_find_query = self.find_query.clone();
        }
        self.close_overlay("Find: saltando a resultado");
    }

    fn open_grep(&mut self) {
        self.grep_query.clear();
        self.grep_results.clear();
        self.grep_cursor = 0;
        self.overlay = Overlay::Grep;
        self.status = String::from("Grep: escribe para buscar en archivos visibles");
    }

    fn update_grep_results(&mut self) {
        self.grep_results.clear();
        self.grep_cursor = 0;

        let query = self.grep_query.to_lowercase();
        if query.trim().is_empty() {
            self.status = String::from("Grep: escribe para buscar en archivos visibles");
            return;
        }

        for item in self
            .items
            .iter()
            .filter(|item| !item.is_dir && !item.is_bookmark)
        {
            if self.grep_results.len() >= GREP_RESULT_LIMIT {
                break;
            }

            let Ok(content) = fs::read_to_string(&item.path) else {
                continue;
            };

            let mut match_ordinal = 0;
            for (line_index, line) in content.lines().enumerate() {
                if !line.to_lowercase().contains(&query) {
                    continue;
                }

                self.grep_results.push(GrepResult {
                    path: item.path.clone(),
                    line_index,
                    line_text: line.trim().to_string(),
                    match_ordinal,
                });
                match_ordinal += 1;

                if self.grep_results.len() >= GREP_RESULT_LIMIT {
                    break;
                }
            }
        }

        let suffix = if self.grep_results.len() >= GREP_RESULT_LIMIT {
            "+"
        } else {
            ""
        };
        self.status = format!(
            "Grep: \"{}\" - {}{} resultado(s)",
            self.grep_query,
            self.grep_results.len(),
            suffix
        );
    }

    fn move_grep_cursor(&mut self, delta: isize) {
        let n = self.grep_results.len();
        if n == 0 {
            return;
        }
        self.grep_cursor = ((self.grep_cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }

    fn confirm_grep(&mut self) -> Result<()> {
        let Some(result) = self.grep_results.get(self.grep_cursor).cloned() else {
            return Ok(());
        };

        if let Some(index) = self.items.iter().position(|item| item.path == result.path) {
            self.selected_index = index;
        }

        self.open_file(result.path)?;
        let query = self.grep_query.to_lowercase();
        let matching_preview_line = self
            .preview
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.text.to_lowercase().contains(&query))
            .nth(result.match_ordinal)
            .map(|(index, _)| index)
            .unwrap_or(result.line_index);
        self.preview_scroll = matching_preview_line.min(self.preview.lines.len().saturating_sub(1));
        self.focus = Focus::Preview;
        self.active_find_query = self.grep_query.clone();
        self.overlay = Overlay::None;
        self.status = format!("Grep: jumped to line {}", result.line_index + 1);
        Ok(())
    }

    fn close_grep(&mut self) {
        self.grep_query.clear();
        self.grep_results.clear();
        self.grep_cursor = 0;
        self.overlay = Overlay::None;
        self.status = String::from("Grep closed");
    }

    fn open_recent_files(&mut self) {
        self.config
            .recent_files
            .retain(|path| PathBuf::from(path).exists());
        self.recent_file_cursor = 0;
        if self.config.recent_files.is_empty() {
            self.status = String::from("No recent files yet");
            return;
        }
        self.overlay = Overlay::RecentFiles;
        self.status = String::from("Recent files: Enter=open  Esc=close");
    }

    fn move_recent_file_cursor(&mut self, delta: isize) {
        let n = self.config.recent_files.len();
        if n == 0 {
            return;
        }
        self.recent_file_cursor =
            ((self.recent_file_cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }

    fn open_recent_file(&mut self) -> Result<()> {
        let Some(path) = self
            .config
            .recent_files
            .get(self.recent_file_cursor)
            .map(PathBuf::from)
        else {
            self.close_overlay("No recent file selected");
            return Ok(());
        };

        if !path.exists() {
            self.config.recent_files.remove(self.recent_file_cursor);
            let _ = self.config.save();
            self.status = String::from("Recent file no longer exists");
            return Ok(());
        }

        if let Some(index) = self.items.iter().position(|item| item.path == path) {
            self.selected_index = index;
        }
        self.open_file(path)
    }

    // ── Create folder/file ────────────────────────────────────────────────────

    fn duplicate_selected_item(&mut self) -> Result<()> {
        let Some(source) = self.action_target_path() else {
            self.status = String::from("No hay item para duplicar");
            return Ok(());
        };
        let Some(parent) = source.parent() else {
            self.status = String::from("No se pudo duplicar");
            return Ok(());
        };
        let stem = source
            .file_stem()
            .map(|stem| stem.to_string_lossy().replace(' ', "-"))
            .unwrap_or_else(|| String::from("copia"));
        let base = http::sanitize_file_name(&format!("{stem}-copia"));
        let mut used = std::collections::HashSet::new();
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    used.insert(name.to_lowercase());
                }
            }
        }
        let filename = if source.is_dir() {
            http::unique_name(&mut used, &base, "")
        } else {
            let ext = source
                .extension()
                .map(|ext| format!(".{}", ext.to_string_lossy()))
                .unwrap_or_default();
            http::unique_name(&mut used, &base, &ext)
        };
        let dest = parent.join(filename);
        crate::docs::copy_path(&source, &dest)?;
        self.reload_items()?;
        if let Some(index) = self.items.iter().position(|item| item.path == dest) {
            self.selected_index = index;
        }
        self.status = format!("Duplicado: {}", display_name(&dest));
        Ok(())
    }

    fn request_delete(&mut self) -> Result<()> {
        let Some(target) = self.action_target_path() else {
            self.status = String::from("No hay item para eliminar");
            return Ok(());
        };
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| target.display().to_string());
        self.status = format!("Delete '{name}'?  Enter=confirm  Esc=cancel");
        self.pending_delete = Some(target);
        Ok(())
    }

    fn confirm_delete(&mut self) -> Result<()> {
        let Some(target) = self.pending_delete.take() else {
            return Ok(());
        };
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| target.display().to_string());
        match move_to_trash(&target) {
            Ok(trashed) => {
                if self.current_file.as_ref() == Some(&target) {
                    self.current_file = None;
                    self.preview = crate::markdown::PreviewDocument::default();
                    self.http.view = None;
                }
                self.last_operation = Some(LastOperation::Delete {
                    trashed,
                    original: target,
                });
                self.reload_items()?;
                self.status = format!("Moved to trash: {name}  (u=undo)");
            }
            Err(e) => {
                self.status = format!("Error al eliminar: {e:#}");
            }
        }
        Ok(())
    }

    /// Reverts the last file operation. Restores a deleted item from the trash,
    /// moves a renamed or moved item back, or sends an unwanted copy to the
    /// trash. Only one step is kept: this is a safety net, not a history.
    fn undo_last_operation(&mut self) -> Result<()> {
        let Some(operation) = self.last_operation.take() else {
            self.status = String::from("No hay nada para deshacer");
            return Ok(());
        };

        let outcome: Result<String> = match &operation {
            LastOperation::Delete { trashed, original } => move_path(trashed, original)
                .map(|()| format!("Restaurado: {}", display_name(original))),
            LastOperation::Moved { from, to } => {
                move_path(to, from).map(|()| format!("Revertido: {}", display_name(from)))
            }
            LastOperation::Copied { created } => move_to_trash(created)
                .map(|_| format!("Copia descartada: {}", display_name(created))),
        };

        match outcome {
            Ok(status) => {
                self.reload_items()?;
                self.clear_preview_if_missing();
                self.status = status;
            }
            Err(e) => {
                // Keep the slot so the user can retry once the cause is fixed.
                self.last_operation = Some(operation);
                self.show_alert(format!(
                    "No se pudo deshacer:

{e:#}"
                ));
            }
        }
        Ok(())
    }

    /// Drops the preview when the open file no longer exists on disk.
    fn clear_preview_if_missing(&mut self) {
        let missing = self
            .current_file
            .as_ref()
            .map(|path| !path.exists())
            .unwrap_or(false);
        if missing {
            self.current_file = None;
            self.preview = crate::markdown::PreviewDocument::default();
            self.http.view = None;
            self.file_mtime = None;
        }
    }

    fn open_rename(&mut self) -> Result<()> {
        let Some(target) = self.action_target_path() else {
            self.status = String::from("No hay item para renombrar");
            return Ok(());
        };
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        self.rename_input = name;
        self.overlay = Overlay::Rename;
        Ok(())
    }

    fn confirm_rename(&mut self) {
        let new_name = self.rename_input.trim().to_string();
        if new_name.is_empty() {
            self.close_overlay("Nombre vacio, cancelado");
            return;
        }
        let Some(target) = self.action_target_path() else {
            self.close_overlay("No hay item para renombrar");
            return;
        };
        let Some(parent) = target.parent() else {
            self.close_overlay("No se pudo resolver el directorio");
            return;
        };
        let dest = parent.join(&new_name);
        match fs::rename(&target, &dest) {
            Ok(()) => {
                self.last_operation = Some(LastOperation::Moved {
                    from: target.clone(),
                    to: dest.clone(),
                });
                let _ = self.reload_items();
                if let Some(index) = self.items.iter().position(|item| item.path == dest) {
                    self.selected_index = index;
                }
                if dest.is_file() {
                    let _ = self.open_file(dest);
                }
                self.overlay = Overlay::None;
                self.status = format!("Renombrado a: {new_name}  (u para deshacer)");
            }
            Err(e) => {
                self.overlay = Overlay::None;
                self.status = format!("Error al renombrar: {e}");
            }
        }
    }

    fn open_create(&mut self) {
        self.create_kind = CreateKind::File;
        self.create_name.clear();
        self.create_step = CreateStep::ChooseKind;
        self.overlay = Overlay::Create;
        self.status = String::from("Crear: elige el tipo con ↑↓, Enter para confirmar");
    }

    fn current_tree_dir(&self) -> Option<PathBuf> {
        let item = self.items.get(self.selected_index)?;
        if item.is_dir {
            Some(item.path.clone())
        } else {
            item.path.parent().map(|p| p.to_path_buf())
        }
    }

    fn confirm_create(&mut self) {
        let name = self.create_name.trim().to_string();
        if name.is_empty() {
            self.status = String::from("Nombre vacío, cancelado");
            self.overlay = Overlay::None;
            return;
        }
        let Some(dir) = self.current_tree_dir() else {
            self.status = String::from("No se pudo determinar el directorio");
            self.overlay = Overlay::None;
            return;
        };
        let target = dir.join(&name);
        let result = match self.create_kind {
            CreateKind::Folder => fs::create_dir_all(&target),
            CreateKind::File => {
                if let Some(parent) = target.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                fs::write(&target, "").map(|_| ())
            }
        };
        match result {
            Ok(()) => {
                self.expanded_dirs.insert(dir);
                let _ = self.reload_items();
                if target.is_file() {
                    if let Some(index) = self.items.iter().position(|item| item.path == target) {
                        self.selected_index = index;
                    }
                    let _ = self.open_file(target.clone());
                } else if let Some(index) = self.items.iter().position(|item| item.path == target) {
                    self.selected_index = index;
                    self.overlay = Overlay::None;
                } else {
                    self.overlay = Overlay::None;
                }
                let kind_label = match self.create_kind {
                    CreateKind::Folder => "Carpeta",
                    CreateKind::File => "Archivo",
                };
                self.status = format!("{kind_label} creado: {name}");
            }
            Err(e) => {
                self.status = format!("Error al crear: {e}");
                self.overlay = Overlay::None;
            }
        }
    }

    // ── HTTP ──────────────────────────────────────────────────────────────────

    pub fn http_response_focused(&self) -> bool {
        self.http.view.is_some() && self.http.response_focus
    }

    pub fn http_busy(&self) -> bool {
        self.http.session.in_flight.is_some()
    }

    /// The last response of the open request, if it was ever sent.
    pub fn current_http_response(&self) -> Option<&HttpResponse> {
        let view = self.http.view.as_ref()?;
        let key = Self::response_key(&view.request_path);
        self.http
            .session
            .responses
            .get(&key)
            .or_else(|| self.http.session.responses.get(&view.request_path))
    }

    /// The request on the wire, when it is the open one.
    pub fn current_request_in_flight(&self) -> Option<&http::InFlight> {
        let view = self.http.view.as_ref()?;
        self.http.session.in_flight.as_ref().filter(|in_flight| {
            Self::response_key(&in_flight.request_path) == Self::response_key(&view.request_path)
        })
    }

    fn active_environment_name(&self, root: &Path) -> Option<String> {
        studio::env_name_in(&self.config.http_environments, root).map(str::to_string)
    }

    fn response_key(path: &Path) -> PathBuf {
        http::canonical_path(path)
    }

    /// Rebuilds the request pane when the open file is a request of an
    /// OpenCollection, and clears the HTTP view for any other file.
    fn refresh_http_view(&mut self) {
        let Some(path) = self.current_file.clone() else {
            self.http.view = None;
            return;
        };
        let Some(root) = http::request_collection_root(&path) else {
            self.http.view = None;
            return;
        };

        let (environments, mut warnings) = http::load_environments(&root);
        let active = self.active_environment_name(&root);
        let environment = active
            .as_deref()
            .and_then(|name| environments.iter().find(|env| env.name == name));
        if let (Some(name), None) = (active.as_deref(), environment) {
            warnings.push(format!("El environment '{name}' ya no existe"));
        }
        let environment_name = environment.map(|env| env.name.clone());

        let spec = fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|content| http::parse_request(&content));
        let spec = match spec {
            Ok(spec) => {
                let resolved = http::resolve_request(&root, &path, &spec, environment);
                self.preview =
                    http::request_preview(&spec, &resolved, environment_name.as_deref(), &warnings);
                Some(spec)
            }
            Err(err) => {
                self.preview = http::error_preview(&format!("{err:#}"));
                None
            }
        };
        self.preview_scroll = self
            .preview_scroll
            .min(self.preview.lines.len().saturating_sub(1));
        self.preview_link_cursor = None;

        self.http.view = Some(HttpView {
            collection_root: root,
            request_path: path,
            spec,
            environment: environment_name,
            environments,
        });
    }

    /// Status shown when opening a request or a Postman export.
    fn http_open_status(&self, path: &Path) -> Option<String> {
        if let Some(view) = &self.http.view {
            let environment = view.environment.as_deref().unwrap_or("sin environment");
            return Some(format!(
                "Request HTTP · env: {environment} · :@http abre el estudio"
            ));
        }
        http::is_postman_export(path).then(|| {
            String::from("Export de Postman. El estudio (:@http) edita collections OpenCollection.")
        })
    }

    fn send_http_request(&mut self) -> Result<()> {
        if self.http.view.is_none() {
            self.show_alert(
                "No hay un request abierto.

Abri el estudio con :@http. Si no hay collection, Enter crea una de ejemplo.",
            );
            return Ok(());
        }
        if let Some(in_flight) = &self.http.session.in_flight {
            self.status = format!(
                "Ya hay un request en curso: {} (Esc lo abandona)",
                in_flight.label
            );
            return Ok(());
        }

        // Re-read the request, its folders and environments: any of them may
        // have changed since the file was opened.
        self.refresh_http_view();
        let Some(view) = self.http.view.as_ref() else {
            return Ok(());
        };
        let Some(spec) = view.spec.as_ref() else {
            self.status = String::from("El request tiene errores: revisalo con Shift+E");
            return Ok(());
        };
        let environment = view
            .environment
            .as_deref()
            .and_then(|name| view.environments.iter().find(|env| env.name == name));
        let resolved =
            http::resolve_request(&view.collection_root, &view.request_path, spec, environment);
        // A URL with unresolved variables cannot reach any server.
        if resolved.url.contains("{{") {
            let in_url: Vec<&str> = resolved
                .unresolved
                .iter()
                .map(String::as_str)
                .filter(|name| resolved.url.contains(name))
                .collect();
            self.show_alert(format!(
                "La URL tiene variables sin resolver: {}

Elegi un environment con e en el estudio, o con :@http env.",
                in_url.join(", ")
            ));
            return Ok(());
        }
        let unresolved = resolved.unresolved.len();
        let in_flight = http::spawn_request(view.request_path.clone(), resolved);

        self.status = if unresolved > 0 {
            format!(
                "Enviando {} · {unresolved} variable(s) sin resolver",
                in_flight.label
            )
        } else {
            format!("Enviando {}", in_flight.label)
        };
        self.http.session.in_flight = Some(in_flight);
        self.http.response_scroll = 0;
        Ok(())
    }

    /// Stops waiting for the request on the wire. The worker thread cannot be
    /// interrupted, so its eventual result is simply discarded.
    fn abandon_http_request(&mut self) {
        if let Some(in_flight) = self.http.session.in_flight.take() {
            self.status = format!("Request abandonado: {}", in_flight.label);
        }
    }

    /// Collects the response of the request on the wire once it is done.
    /// Called on every tick of the UI loop.
    pub fn poll_http(&mut self) {
        if self.studio.autosave_due() {
            let _ = self.flush_studio_save();
        }
        let Some(in_flight) = self.http.session.in_flight.as_ref() else {
            return;
        };
        let Some(response) = in_flight.try_finish() else {
            return;
        };
        let path = Self::response_key(&in_flight.request_path);
        self.http.session.in_flight = None;
        self.status = response_summary(&response);

        let is_open = self
            .http
            .view
            .as_ref()
            .map(|view| Self::response_key(&view.request_path) == path)
            .unwrap_or(false);
        if is_open {
            self.http.response_scroll = 0;
            // Errors are explained in the body tab: never leave them hidden.
            if response.error.is_some() {
                self.http.response_tab = ResponseTab::Body;
            }
            if self.focus == Focus::Preview {
                self.http.response_focus = true;
            }
        }
        self.http.session.responses.insert(path, response);
    }

    // ── SQL studio ───────────────────────────────────────────────────────────

    /// `:@kp`: opens the `.kdbx` under the cursor, or else the last one used.
    fn open_kp_studio(&mut self) {
        let selected = self
            .selected_item_path()
            .filter(|path| is_keepass_file(path));
        let last = Some(PathBuf::from(&self.config.keepass_last_db))
            .filter(|path| !self.config.keepass_last_db.is_empty() && path.is_file());
        match selected.or(last) {
            Some(path) => self.open_kp(&path),
            None => {
                self.status = String::from("Parate sobre un archivo .kdbx y abrilo con Enter");
            }
        }
    }

    fn open_kp(&mut self, path: &Path) {
        self.json_viewer_active = false;
        self.overlay = Overlay::None;
        self.kp.open(path);
        let shown = path.display().to_string();
        if self.config.keepass_last_db != shown {
            self.config.keepass_last_db = shown;
            let _ = self.config.save();
        }
        self.status = format!("KeePass: clave maestra de {}", self.kp.file_name());
    }

    fn handle_kp_key(&mut self, key: KeyEvent) {
        match self.kp.handle_key(key) {
            // The status is drawn inside the studio: drop a stale one.
            KpOutcome::Stay => self.status.clear(),
            KpOutcome::Status(status) => self.status = status,
            KpOutcome::Closed => self.status = String::from("KeePass cerrado"),
        }
    }

    /// Runs the KeePass timers: the decrypt in flight, the clipboard
    /// countdown and the auto-lock.
    pub fn poll_kp(&mut self) {
        if let Some(status) = self.kp.poll() {
            self.status = status;
        }
    }

    pub fn kp_busy(&self) -> bool {
        self.kp.busy()
    }

    fn open_notes(&mut self) -> Result<()> {
        let dir = notes::notes_dir(&self.config.notes_dir)?;
        self.json_viewer_active = false;
        self.overlay = Overlay::None;
        self.notes.open(dir);
        Ok(())
    }

    fn handle_notes_key(&mut self, key: KeyEvent) {
        match self.notes.handle_key(key) {
            NotesOutcome::Stay => {}
            NotesOutcome::Closed => self.status = String::from("Notas cerrado"),
            NotesOutcome::Copy => {
                let copied = clipboard::set(self.notes.editor.text(), false);
                self.notes.message = String::from(if copied {
                    "Nota copiada"
                } else {
                    "No se pudo acceder al portapapeles"
                });
            }
            NotesOutcome::Delete(path) => {
                self.notes.message = match move_to_trash(&path) {
                    Ok(_) => {
                        self.notes.forget(&path);
                        String::from("Nota movida a la papelera")
                    }
                    Err(err) => format!("No se pudo borrar: {err:#}"),
                };
            }
        }
    }

    fn open_sql_studio(&mut self) -> Result<()> {
        let dir = sql_studio::connections_dir(&self.config.sql_connections_dir)?;
        let connections = sql_studio::ensure_library(&dir)?;
        let reopened = self.sql.connections_root.as_ref() == Some(&dir);
        self.sql.connections = if reopened {
            sql_studio::refresh(&dir, &self.sql.connections)
        } else {
            connections
        };
        self.sql.connections_root = Some(dir);
        self.sql.clamp_cursor();
        self.sql.reload_unchanged_tabs();
        self.sql.active = true;
        self.activate_sole_sql_environments()?;
        self.status = String::from("Estudio SQL");
        Ok(())
    }

    /// Auto-picks the only environment of any connection that has exactly
    /// one and none chosen yet — same nicety `:@http` does for collections
    /// with a single environment.
    fn activate_sole_sql_environments(&mut self) -> Result<()> {
        let mut changed = false;
        for connection in &self.sql.connections {
            if connection.environments.len() != 1 {
                continue;
            }
            if studio::env_name_in(&self.config.sql_environments, &connection.path).is_some() {
                continue;
            }
            let key = studio::collection_env_key(&connection.path);
            self.config
                .sql_environments
                .insert(key, connection.environments[0].name.clone());
            changed = true;
        }
        if changed {
            self.config.save()?;
        }
        Ok(())
    }

    /// Re-scans the library from disk after a CRUD op, keeping the tree
    /// expansion state and clamping the cursor to the new row count.
    fn refresh_sql_library(&mut self) {
        let Some(root) = self.sql.connections_root.clone() else {
            return;
        };
        self.sql.connections = sql_studio::refresh(&root, &self.sql.connections);
        self.sql.clamp_cursor();
    }

    fn open_sql_prompt(&mut self, kind: SqlPromptKind, title: &str) {
        self.sql.prompt = Some(SqlPrompt {
            kind,
            title: title.to_string(),
            input: String::new(),
        });
    }

    fn open_sql_prompt_prefilled(&mut self, kind: SqlPromptKind, title: &str, input: String) {
        self.sql.prompt = Some(SqlPrompt {
            kind,
            title: title.to_string(),
            input,
        });
    }

    fn handle_sql_key(&mut self, key: KeyEvent) -> Result<()> {
        if let Some(asking) = self.sql.exit_prompt {
            return self.handle_sql_exit_prompt_key(asking, key);
        }
        if self.sql.form.is_some() {
            return self.handle_sql_form_key(key);
        }
        if self.sql.prompt.is_some() {
            return self.handle_sql_prompt_key(key);
        }
        if self.handle_sql_tab_key(key) {
            return Ok(());
        }
        match self.sql.focus {
            SqlFocus::Tree => self.handle_sql_tree_key(key),
            SqlFocus::Query => self.handle_sql_query_key(key),
            SqlFocus::Results => {
                self.handle_sql_results_key(key);
                Ok(())
            }
        }
    }

    /// The keys that work on any panel: those of the tabs and, where they
    /// do not type, Shift+1..5. Returns whether the key was one of them.
    fn handle_sql_tab_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = is_ctrl(&key);
        match key.code {
            KeyCode::Char('t') if ctrl => {
                self.sql.new_tab();
                self.sql.focus = SqlFocus::Query;
                self.status = String::from("Pestaña nueva");
            }
            KeyCode::Char('w') if ctrl => self.try_close_sql_tab(),
            KeyCode::F(2) | KeyCode::F(3) => {
                self.sql.cycle_tab(key.code == KeyCode::F(3));
                self.status.clear();
            }
            KeyCode::Char(c) if !ctrl && self.sql.focus != SqlFocus::Query => {
                // Spanish keyboards have other symbols on Shift+2 and 3.
                let level = match c {
                    '!' => 1,
                    '@' | '"' => 2,
                    '#' | '·' => 3,
                    '$' => 4,
                    '%' => 5,
                    _ => return false,
                };
                self.sql.split_level = level;
                self.status = format!("Separacion ajustada: {level}");
            }
            _ => return false,
        }
        true
    }

    /// Closes the studio. The tabs stay for when it is opened again.
    fn close_sql(&mut self) {
        self.sql.close();
        self.status = String::from("SQL cerrado");
    }

    /// Closes the current tab, but asks first if it has text that has not
    /// been saved or run since the last edit.
    fn try_close_sql_tab(&mut self) {
        if self.sql.tab().is_dirty() {
            self.sql.tab_mut().query_input.close_suggestions();
            self.sql.exit_prompt = Some(SqlExitPrompt::CloseTab);
        } else {
            self.sql.close_tab(self.sql.current);
            self.status = String::from("Pestaña cerrada");
        }
    }

    /// Exits mdnav, unless that would lose unsaved queries: then it shows
    /// the first one and asks.
    fn quit(&mut self) {
        let Some(index) = self.sql.tabs.iter().position(|tab| tab.is_dirty()) else {
            self.running = false;
            return;
        };
        self.sql.reload_unchanged_tabs();
        self.sql.active = true;
        self.sql.current = index;
        self.sql.focus = SqlFocus::Query;
        self.sql.exit_prompt = Some(SqlExitPrompt::Quit);
        self.status.clear();
    }

    fn handle_sql_exit_prompt_key(&mut self, asking: SqlExitPrompt, key: KeyEvent) -> Result<()> {
        match (asking, key.code) {
            (SqlExitPrompt::CloseTab, KeyCode::Char('g' | 'G')) => {
                self.sql.exit_prompt = None;
                let tab = self.sql.tab();
                if let Some(loaded) = tab.loaded_query.as_ref() {
                    if let Err(err) = sql_studio::write_query(loaded, tab.query_input.text()) {
                        self.status = format!("No se pudo guardar la query: {err}");
                        return Ok(());
                    }
                    self.sql.close_tab(self.sql.current);
                    self.status = String::from("Cambios guardados");
                } else {
                    // Ad-hoc text with nothing backing it on disk: ask for a
                    // name instead of silently dropping it.
                    let connection = self.sql.active_index();
                    let dir = connection.map(|ci| self.sql.connections[ci].path.clone());
                    self.ask_sql_query_name(dir, true);
                }
            }
            (SqlExitPrompt::CloseTab, KeyCode::Char('d' | 'D')) => {
                self.sql.exit_prompt = None;
                self.sql.close_tab(self.sql.current);
                self.status = String::from("Cambios descartados");
            }
            (SqlExitPrompt::Quit, KeyCode::Char('d' | 'D')) => self.running = false,
            (_, KeyCode::Esc) => {
                self.sql.exit_prompt = None;
                // Shift+G asks twice: do not leave it half way.
                self.pending_cd = None;
                self.status = String::from("Seguis editando");
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_sql_tree_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc => self.close_sql(),
            KeyCode::Tab => self.sql.cycle_focus(),
            KeyCode::BackTab => self.sql.cycle_focus_back(),
            KeyCode::Up | KeyCode::Char('k') => self.sql.move_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.sql.move_cursor(1),
            KeyCode::Enter => self.activate_sql_row()?,
            KeyCode::Char('c') => self.sql.form = Some(SqlConnForm::new_connection()),
            KeyCode::Char('e') => self.start_edit_sql_row(),
            KeyCode::Char('E') => self.start_new_sql_environment(),
            KeyCode::Char('n') => self.start_new_sql_query(),
            KeyCode::Char('r') => self.start_rename_sql_row(),
            KeyCode::Char('y') => self.duplicate_sql_row(),
            KeyCode::Char('x') => self.start_delete_sql_row(),
            _ => {}
        }
        Ok(())
    }

    fn handle_sql_query_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = is_ctrl(&key);
        if !self.sql.tab().query_input.suggestions.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.sql.tab_mut().query_input.move_selection(-1);
                    return Ok(());
                }
                KeyCode::Down => {
                    self.sql.tab_mut().query_input.move_selection(1);
                    return Ok(());
                }
                KeyCode::Tab => {
                    if self.sql.tab_mut().query_input.accept() {
                        self.sql.suggest(false);
                    }
                    return Ok(());
                }
                KeyCode::Esc => {
                    self.sql.tab_mut().query_input.close_suggestions();
                    return Ok(());
                }
                // Anything else moves on; typing asks for them again below.
                _ => self.sql.tab_mut().query_input.close_suggestions(),
            }
        }
        match key.code {
            KeyCode::Esc => self.close_sql(),
            KeyCode::Tab => self.sql.cycle_focus(),
            KeyCode::BackTab => self.sql.cycle_focus_back(),
            KeyCode::F(5) => self.run_sql_query(),
            KeyCode::F(4) => self.sql.query_expanded = !self.sql.query_expanded,
            KeyCode::Char(' ') if ctrl => {
                self.load_sql_tables_for_suggestions();
                self.sql.suggest(true);
            }
            KeyCode::Char('c') if ctrl => self.copy_sql_query(),
            _ => {
                let changed = self.sql.tab_mut().query_input.handle_key(key) == EditorKey::Changed;
                let typed = matches!(key.code, KeyCode::Char(_)) && !ctrl;
                if changed && (typed || key.code == KeyCode::Backspace) {
                    self.load_sql_tables_for_suggestions();
                    self.sql.suggest(false);
                }
            }
        }
        Ok(())
    }

    fn copy_sql_query(&mut self) {
        let query = self.sql.tab().query_input.text();
        self.status = String::from(if query.trim().is_empty() {
            "No hay query para copiar"
        } else if clipboard::set(query, false) {
            "Query copiada"
        } else {
            "No se pudo acceder al portapapeles"
        });
    }

    /// The suggestions come from the same table list as the tree. Loads it
    /// in the background the first time the user types; a failure is left
    /// on the tree, where Enter retries.
    fn load_sql_tables_for_suggestions(&mut self) {
        let Some(ci) = self.sql.active_index() else {
            return;
        };
        let connection = &self.sql.connections[ci];
        if self.sql.schema_in_flight.is_some()
            || connection.tables.is_some()
            || connection.tables_error.is_some()
        {
            return;
        }
        let resolved = resolve_sql_environment(connection, &self.config.sql_environments);
        let Some((_, engine, value)) = resolved else {
            return;
        };
        // Opening a sqlite file that does not exist would create it.
        if engine == sql::Engine::Sqlite && !Path::new(&value).exists() {
            return;
        }
        self.sql.schema_in_flight = Some((ci, sql::spawn_schema(engine, value)));
    }

    /// Moving, selecting and copying in the result. Returns whether the
    /// key was one of those.
    fn handle_sql_grid_key(&mut self, key: KeyEvent) -> bool {
        let tab = self.sql.tab_mut();
        let Some(result) = tab.result.as_ref() else {
            return false;
        };
        let grid = &mut tab.grid;
        let ctrl = is_ctrl(&key);
        let copy = match key.code {
            KeyCode::Char('y') => Some(false),
            KeyCode::Char('Y') => Some(true),
            KeyCode::Char('c') if ctrl => Some(false),
            _ => None,
        };
        if let Some(headers) = copy {
            let copied = match &result.error {
                Some(error) => Some((error.clone(), String::from("Error copiado"))),
                None => grid.copy(result, headers),
            };
            self.status = match copied {
                None => String::from("No hay nada para copiar"),
                Some((text, what)) if clipboard::set(&text, false) => what,
                Some(_) => String::from("No se pudo acceder al portapapeles"),
            };
            return true;
        }
        let step = match key.code {
            KeyCode::Up | KeyCode::Char('k') => Some((-1, 0)),
            KeyCode::Down | KeyCode::Char('j') => Some((1, 0)),
            KeyCode::Left | KeyCode::Char('h') => Some((0, -1)),
            KeyCode::Right | KeyCode::Char('l') => Some((0, 1)),
            KeyCode::Home => Some((0, isize::MIN)),
            KeyCode::End => Some((0, isize::MAX)),
            KeyCode::Char('g') => Some((isize::MIN, 0)),
            KeyCode::Char('G') => Some((isize::MAX, 0)),
            _ => None,
        };
        match key.code {
            _ if step.is_some() => {
                let (rows, cols) = step.unwrap_or_default();
                let shift = key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::SHIFT);
                if shift && !matches!(key.code, KeyCode::Char(_)) {
                    grid.start_selection();
                }
                grid.move_by(result, rows, cols);
            }
            KeyCode::Char('a') if ctrl => grid.select_all(result),
            KeyCode::Char('v') => grid.toggle_selection(false),
            KeyCode::Char('V') => grid.toggle_selection(true),
            KeyCode::Esc if grid.is_selecting() => grid.clear_selection(),
            _ => return false,
        }
        self.status.clear();
        true
    }

    fn handle_sql_results_key(&mut self, key: KeyEvent) {
        if self.sql.tab().in_flight.is_some() {
            match key.code {
                KeyCode::Esc => self.close_sql(),
                KeyCode::Char('x') => self.cancel_sql_query(),
                KeyCode::Tab => self.sql.cycle_focus(),
                KeyCode::BackTab => self.sql.cycle_focus_back(),
                _ => {}
            }
            return;
        }
        if self.handle_sql_grid_key(key) {
            return;
        }
        match key.code {
            KeyCode::F(5) => self.run_sql_query(),
            KeyCode::Esc => self.close_sql(),
            KeyCode::Tab => self.sql.cycle_focus(),
            KeyCode::BackTab => self.sql.cycle_focus_back(),
            // Shift+0 is `=` on Spanish keyboards.
            KeyCode::Char(')' | '=') => {
                self.sql.result_expanded = !self.sql.result_expanded;
            }
            KeyCode::PageDown => {
                if self
                    .sql
                    .tab()
                    .result
                    .as_ref()
                    .is_some_and(|result| result.has_more)
                {
                    let next = self
                        .sql
                        .tab()
                        .result
                        .as_ref()
                        .map(|r| r.offset)
                        .unwrap_or(0)
                        + sql::PAGE_SIZE;
                    self.fetch_sql_page(next);
                }
            }
            KeyCode::PageUp => {
                let current = self
                    .sql
                    .tab()
                    .result
                    .as_ref()
                    .map(|r| r.offset)
                    .unwrap_or(0);
                if current > 0 {
                    self.fetch_sql_page(current.saturating_sub(sql::PAGE_SIZE));
                }
            }
            _ => {}
        }
    }

    fn cancel_sql_query(&mut self) {
        if let Some(in_flight) = self.sql.tab().in_flight.as_ref() {
            in_flight.cancel();
            self.status = String::from("Cancelando consulta...");
        }
    }

    fn fetch_sql_page(&mut self, offset: usize) {
        if self.sql.tab().in_flight.is_some() || self.sql.tab().last_run_query.is_empty() {
            return;
        }
        self.status = format!("Cargando desde la fila {}...", offset + 1);
        self.sql.tab_mut().in_flight = Some(sql::spawn_query(
            self.sql.tab().last_run_engine,
            self.sql.tab().last_run_db_path.clone(),
            self.sql.tab().last_run_query.clone(),
            offset,
            self.sql.tab().last_run_read_only,
        ));
    }

    fn activate_sql_row(&mut self) -> Result<()> {
        match self.sql.selected_row() {
            Some(SqlRow::Connection(ci)) => {
                self.sql.toggle_expanded(ci);
                self.sql.tab_mut().active_connection = Some(self.sql.connections[ci].path.clone());
                self.status = format!("Conexion activa: {}", self.sql.connections[ci].name);
            }
            Some(SqlRow::Environment(ci, ei)) => {
                let connection = &self.sql.connections[ci];
                let env_name = connection.environments[ei].name.clone();
                let key = studio::collection_env_key(&connection.path);
                self.sql.tab_mut().active_connection = Some(connection.path.clone());
                self.config.sql_environments.insert(key, env_name.clone());
                self.config.save()?;
                self.status = format!("Entorno activo: {env_name}");
            }
            Some(SqlRow::Query(ci, qi)) => {
                let path = self.sql.connections[ci].queries[qi].path.clone();
                self.open_sql_query(path)?;
            }
            Some(SqlRow::TablesGroup(ci)) => self.toggle_sql_tables(ci),
            Some(SqlRow::Schema(ci, ti)) => self.sql.toggle_schema(ci, ti),
            Some(SqlRow::Table(ci, ti)) => {
                if let Some(table) = self.sql.connections[ci]
                    .tables
                    .as_mut()
                    .and_then(|tables| tables.get_mut(ti))
                {
                    table.expanded = !table.expanded;
                }
            }
            Some(SqlRow::Column(..)) => {}
            None => self.status = String::from("No hay conexiones. c crea una nueva"),
        }
        Ok(())
    }

    /// Expands/collapses a connection's "Tablas" branch, loading the schema
    /// on first expand (or re-loading it if it previously failed).
    fn toggle_sql_tables(&mut self, ci: usize) {
        if let Some((loading, _)) = self.sql.schema_in_flight.as_ref() {
            if *loading == ci {
                // Already on its way for the query suggestions: just show it.
                self.sql.connections[ci].tables_expanded = true;
                return;
            }
            self.status = String::from("Ya se esta cargando el esquema de otra conexion");
            return;
        }
        let connection = &self.sql.connections[ci];
        if connection.tables.is_some() {
            self.sql.connections[ci].tables_expanded = !connection.tables_expanded;
            return;
        }
        let resolved = resolve_sql_environment(connection, &self.config.sql_environments);
        self.sql.connections[ci].tables_expanded = true;
        let Some((_, engine, value)) = resolved else {
            self.sql.connections[ci].tables_error = Some(String::from(
                "Elegi un entorno primero (Enter sobre un entorno)",
            ));
            return;
        };
        self.sql.connections[ci].tables_error = None;
        self.status = String::from("Cargando tablas...");
        self.sql.schema_in_flight = Some((ci, sql::spawn_schema(engine, value)));
    }

    /// Goes to the tab that has the query open, or opens it in one.
    fn open_sql_query(&mut self, path: PathBuf) -> Result<()> {
        if let Some(index) = self.sql.tab_of(&path) {
            self.sql.current = index;
            self.sql.focus = SqlFocus::Query;
            self.status.clear();
            return Ok(());
        }
        match sql_studio::read_query(&path) {
            Ok(contents) => {
                self.sql.load_in_tab(path.clone(), contents);
                self.sql.focus_query(&path);
                self.sql.use_connection_of(&path);
                self.sql.focus = SqlFocus::Query;
                self.status = String::from("Query cargada");
            }
            Err(err) => self.status = format!("No se pudo abrir la query: {err}"),
        }
        Ok(())
    }

    fn start_new_sql_query(&mut self) {
        self.ask_sql_query_name(None, false);
    }

    /// Asks for the name to save the current tab under, in `connection` or
    /// else in the one under the tree cursor.
    fn ask_sql_query_name(&mut self, connection: Option<PathBuf>, close_tab: bool) {
        let Some(connection_dir) = connection.or_else(|| self.sql.selected_connection_dir()) else {
            self.status = String::from("Primero crea una conexion con c");
            return;
        };
        self.open_sql_prompt(
            SqlPromptKind::NewQueryName {
                connection_dir,
                close_tab,
            },
            "Nombre de la query nueva",
        );
    }

    fn start_new_sql_environment(&mut self) {
        let Some(connection_dir) = self.sql.selected_connection_dir() else {
            self.status = String::from("Primero crea una conexion con c");
            return;
        };
        let Some(connection) = self
            .sql
            .connections
            .iter()
            .find(|connection| connection.path == connection_dir)
        else {
            return;
        };
        self.sql.form = Some(SqlConnForm::new_environment(
            connection_dir,
            connection.name.clone(),
            connection.engine,
        ));
    }

    /// `e` on a connection or an environment opens the form on that
    /// environment's value. On a connection row it is the environment a
    /// query would run against; a connection with none gets a new one.
    fn start_edit_sql_row(&mut self) {
        let (ci, ei) = match self.sql.selected_row() {
            Some(SqlRow::Environment(ci, ei)) => (ci, Some(ei)),
            Some(SqlRow::Connection(ci)) => (ci, None),
            _ => {
                self.status = String::from("e edita una conexion o un entorno");
                return;
            }
        };
        let connection = &self.sql.connections[ci];
        let ei = ei.or_else(|| {
            match resolve_sql_environment(connection, &self.config.sql_environments) {
                Some((name, _, _)) => connection
                    .environments
                    .iter()
                    .position(|environment| environment.name == name),
                None => (!connection.environments.is_empty()).then_some(0),
            }
        });
        let form = match ei {
            Some(ei) => SqlConnForm::edit_environment(
                connection.path.clone(),
                connection.name.clone(),
                connection.engine,
                &connection.environments[ei],
            ),
            None => SqlConnForm::new_environment(
                connection.path.clone(),
                connection.name.clone(),
                connection.engine,
            ),
        };
        self.sql.form = Some(form);
    }

    fn handle_sql_form_key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key
            .modifiers
            .contains(crossterm::event::KeyModifiers::CONTROL);
        let Some(form) = self.sql.form.as_mut() else {
            return Ok(());
        };
        match key.code {
            KeyCode::Esc => {
                self.sql.form = None;
                self.status = String::from("Cancelado");
            }
            KeyCode::Enter => self.save_sql_form()?,
            KeyCode::Char('t' | 'T') if ctrl => self.start_sql_form_test(),
            KeyCode::F(5) => self.start_sql_form_test(),
            KeyCode::Char('r' | 'R') if ctrl => form.reveal_password = !form.reveal_password,
            KeyCode::Tab | KeyCode::Down => form.move_focus(1),
            KeyCode::BackTab | KeyCode::Up => form.move_focus(-1),
            KeyCode::Left => form.cycle(-1),
            KeyCode::Right => form.cycle(1),
            KeyCode::Backspace => form.backspace(),
            KeyCode::Char(c) if !ctrl => form.type_char(c),
            _ => {}
        }
        Ok(())
    }

    /// Tries the connection the form currently describes, without saving
    /// anything. The result shows up inside the form (`poll_sql`).
    fn start_sql_form_test(&mut self) {
        let Some(form) = self.sql.form.as_mut() else {
            return;
        };
        if matches!(form.test, Some(SqlFormTest::Running(_))) {
            return;
        }
        match form.connection_value() {
            Ok(value) => {
                form.error = None;
                form.test = Some(SqlFormTest::Running(sql::spawn_test(form.engine, value)));
            }
            Err(err) => form.error = Some(err),
        }
    }

    /// Enter in the form: validates, writes the connection or environment
    /// and closes. On any error the form stays open showing it.
    fn save_sql_form(&mut self) -> Result<()> {
        let Some(form) = self.sql.form.as_mut() else {
            return Ok(());
        };
        let value = match form.connection_value() {
            Ok(value) => value,
            Err(err) => {
                form.error = Some(err);
                return Ok(());
            }
        };
        let mode = form.mode.clone();
        let engine = form.engine;
        let name = form.name.trim().to_string();
        let secret = form.secret;
        let read_only = form.read_only;
        let outcome = match &mode {
            SqlFormMode::NewConnection => {
                let Some(root) = self.sql.connections_root.clone() else {
                    return Ok(());
                };
                sql_studio::create_connection(&root, &name, engine, &value, secret, read_only)
                    .map(|path| (path, format!("Conexion \"{name}\" creada")))
            }
            SqlFormMode::NewEnvironment { connection_dir, .. } => {
                sql_studio::create_environment(connection_dir, &name, &value, secret, read_only)
                    .map(|()| (connection_dir.clone(), format!("Entorno \"{name}\" creado")))
            }
            SqlFormMode::EditEnvironment {
                connection_dir,
                env_name,
                ..
            } => {
                sql_studio::update_environment(connection_dir, env_name, &value, secret, read_only)
                    .map(|()| {
                        (
                            connection_dir.clone(),
                            format!("Entorno \"{env_name}\" actualizado"),
                        )
                    })
            }
        };
        match outcome {
            Ok((path, message)) => {
                self.sql.form = None;
                self.refresh_sql_library();
                if matches!(mode, SqlFormMode::EditEnvironment { .. }) {
                    // The cached table list came from the old value.
                    self.sql.forget_schema(&path);
                }
                self.sql.focus_connection(&path);
                self.activate_sole_sql_environments()?;
                self.status = message;
            }
            Err(err) => {
                if let Some(form) = self.sql.form.as_mut() {
                    form.error = Some(err.to_string());
                }
            }
        }
        Ok(())
    }

    fn start_rename_sql_row(&mut self) {
        match self.sql.selected_row() {
            Some(SqlRow::Connection(ci)) => {
                let connection = &self.sql.connections[ci];
                let path = connection.path.clone();
                let name = connection.name.clone();
                self.open_sql_prompt_prefilled(
                    SqlPromptKind::RenameConnection { path },
                    "Nuevo nombre de la conexion",
                    name,
                );
            }
            Some(SqlRow::Environment(ci, ei)) => {
                let connection_dir = self.sql.connections[ci].path.clone();
                let old_name = self.sql.connections[ci].environments[ei].name.clone();
                self.open_sql_prompt_prefilled(
                    SqlPromptKind::RenameEnvironment {
                        connection_dir,
                        old_name: old_name.clone(),
                    },
                    "Nuevo nombre del entorno",
                    old_name,
                );
            }
            Some(SqlRow::Query(ci, qi)) => {
                let query = &self.sql.connections[ci].queries[qi];
                let path = query.path.clone();
                let name = query.name.clone();
                self.open_sql_prompt_prefilled(
                    SqlPromptKind::RenameQuery { path },
                    "Nuevo nombre de la query",
                    name,
                );
            }
            Some(
                SqlRow::TablesGroup(_)
                | SqlRow::Schema(..)
                | SqlRow::Table(..)
                | SqlRow::Column(..),
            )
            | None => self.status = String::from("Nada para renombrar"),
        }
    }

    fn duplicate_sql_row(&mut self) {
        match self.sql.selected_row() {
            Some(SqlRow::Connection(ci)) => {
                let path = self.sql.connections[ci].path.clone();
                match sql_studio::duplicate_connection(&path) {
                    Ok(new_path) => {
                        self.refresh_sql_library();
                        self.sql.focus_connection(&new_path);
                        self.status = String::from("Conexion duplicada");
                    }
                    Err(err) => self.status = format!("No se pudo duplicar: {err}"),
                }
            }
            Some(SqlRow::Environment(ci, ei)) => {
                let connection_dir = self.sql.connections[ci].path.clone();
                let name = self.sql.connections[ci].environments[ei].name.clone();
                match sql_studio::duplicate_environment(&connection_dir, &name) {
                    Ok(_new_name) => {
                        self.refresh_sql_library();
                        self.sql.focus_connection(&connection_dir);
                        self.status = String::from("Entorno duplicado");
                    }
                    Err(err) => self.status = format!("No se pudo duplicar: {err}"),
                }
            }
            Some(SqlRow::Query(ci, qi)) => {
                let path = self.sql.connections[ci].queries[qi].path.clone();
                match sql_studio::duplicate_query(&path) {
                    Ok(new_path) => {
                        self.refresh_sql_library();
                        self.sql.focus_query(&new_path);
                        self.status = String::from("Query duplicada");
                    }
                    Err(err) => self.status = format!("No se pudo duplicar: {err}"),
                }
            }
            Some(
                SqlRow::TablesGroup(_)
                | SqlRow::Schema(..)
                | SqlRow::Table(..)
                | SqlRow::Column(..),
            )
            | None => self.status = String::from("Nada para duplicar"),
        }
    }

    fn start_delete_sql_row(&mut self) {
        match self.sql.selected_row() {
            Some(SqlRow::Connection(ci)) => {
                let connection = &self.sql.connections[ci];
                let path = connection.path.clone();
                let label = format!("la conexion \"{}\" y sus queries", connection.name);
                let title = format!("Borrar {label}? Enter confirma / Esc cancela");
                self.open_sql_prompt(
                    SqlPromptKind::ConfirmDeleteConnection { path, label },
                    &title,
                );
            }
            Some(SqlRow::Environment(ci, ei)) => {
                let connection_dir = self.sql.connections[ci].path.clone();
                let name = self.sql.connections[ci].environments[ei].name.clone();
                let label = format!("el entorno \"{name}\"");
                let title = format!("Borrar {label}? Enter confirma / Esc cancela");
                self.open_sql_prompt(
                    SqlPromptKind::ConfirmDeleteEnvironment {
                        connection_dir,
                        name,
                        label,
                    },
                    &title,
                );
            }
            Some(SqlRow::Query(ci, qi)) => {
                let query = &self.sql.connections[ci].queries[qi];
                let path = query.path.clone();
                let label = format!("la query \"{}\"", query.name);
                let title = format!("Borrar {label}? Enter confirma / Esc cancela");
                self.open_sql_prompt(SqlPromptKind::ConfirmDeleteQuery { path, label }, &title);
            }
            Some(
                SqlRow::TablesGroup(_)
                | SqlRow::Schema(..)
                | SqlRow::Table(..)
                | SqlRow::Column(..),
            )
            | None => self.status = String::from("Nada para borrar"),
        }
    }

    fn handle_sql_prompt_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(prompt) = self.sql.prompt.as_ref() else {
            return Ok(());
        };
        let is_confirm = matches!(
            prompt.kind,
            SqlPromptKind::ConfirmDeleteConnection { .. }
                | SqlPromptKind::ConfirmDeleteQuery { .. }
                | SqlPromptKind::ConfirmDeleteEnvironment { .. }
        );
        let Some(prompt) = self.sql.prompt.as_mut() else {
            return Ok(());
        };
        match key.code {
            KeyCode::Esc => {
                self.sql.prompt = None;
                self.status = String::from("Cancelado");
            }
            KeyCode::Enter => self.confirm_sql_prompt()?,
            KeyCode::Backspace if !is_confirm => {
                prompt.input.pop();
            }
            KeyCode::Char(c) if !is_confirm => prompt.input.push(c),
            _ => {}
        }
        Ok(())
    }

    fn confirm_sql_prompt(&mut self) -> Result<()> {
        let Some(prompt) = self.sql.prompt.take() else {
            return Ok(());
        };
        let SqlPrompt { kind, input, .. } = prompt;
        match kind {
            SqlPromptKind::RenameConnection { path } => {
                let new_name = input.trim().to_string();
                match sql_studio::rename_connection(&path, &new_name) {
                    Ok(new_path) => {
                        self.sql.connection_moved(&path, &new_path);
                        let old_key = studio::collection_env_key(&path);
                        if let Some(env_name) = self.config.sql_environments.remove(&old_key) {
                            let new_key = studio::collection_env_key(&new_path);
                            self.config.sql_environments.insert(new_key, env_name);
                            self.config.save()?;
                        }
                        self.refresh_sql_library();
                        self.sql.focus_connection(&new_path);
                        self.status = String::from("Conexion renombrada");
                    }
                    Err(err) => self.status = format!("No se pudo renombrar: {err}"),
                }
            }
            SqlPromptKind::RenameQuery { path } => {
                let new_name = input.trim().to_string();
                match sql_studio::rename_query(&path, &new_name) {
                    Ok(new_path) => {
                        if let Some(index) = self.sql.tab_of(&path) {
                            self.sql.tabs[index].loaded_query = Some(new_path.clone());
                        }
                        self.refresh_sql_library();
                        self.sql.focus_query(&new_path);
                        self.status = String::from("Query renombrada");
                    }
                    Err(err) => self.status = format!("No se pudo renombrar: {err}"),
                }
            }
            SqlPromptKind::NewQueryName {
                connection_dir,
                close_tab,
            } => {
                let name = input.trim().to_string();
                if name.is_empty() {
                    self.status = String::from("Hace falta un nombre");
                    return Ok(());
                }
                let contents = self.sql.tab().query_input.text().to_string();
                match sql_studio::create_query(&connection_dir, &name, &contents) {
                    Ok(path) => {
                        self.refresh_sql_library();
                        self.sql.focus_query(&path);
                        self.sql.use_connection_of(&path);
                        let tab = self.sql.tab_mut();
                        tab.loaded_query = Some(path);
                        tab.loaded_query_snapshot = contents;
                        if close_tab {
                            self.sql.close_tab(self.sql.current);
                        }
                        self.status = format!("Query \"{name}\" creada");
                    }
                    Err(err) => self.status = format!("No se pudo crear la query: {err}"),
                }
            }
            SqlPromptKind::RenameEnvironment {
                connection_dir,
                old_name,
            } => {
                let new_name = input.trim().to_string();
                match sql_studio::rename_environment(&connection_dir, &old_name, &new_name) {
                    Ok(()) => {
                        let key = studio::collection_env_key(&connection_dir);
                        if self.config.sql_environments.get(&key).map(String::as_str)
                            == Some(old_name.as_str())
                        {
                            self.config.sql_environments.insert(key, new_name);
                            self.config.save()?;
                        }
                        self.refresh_sql_library();
                        self.sql.focus_connection(&connection_dir);
                        self.status = String::from("Entorno renombrado");
                    }
                    Err(err) => self.status = format!("No se pudo renombrar: {err}"),
                }
            }
            SqlPromptKind::ConfirmDeleteConnection { path, label } => {
                match sql_studio::delete_connection(&path) {
                    Ok(()) => {
                        self.sql.connection_deleted(&path);
                        let key = studio::collection_env_key(&path);
                        if self.config.sql_environments.remove(&key).is_some() {
                            self.config.save()?;
                        }
                        self.refresh_sql_library();
                        self.status = format!("Borrada {label}");
                    }
                    Err(err) => self.status = format!("No se pudo borrar: {err}"),
                }
            }
            SqlPromptKind::ConfirmDeleteQuery { path, label } => {
                match sql_studio::delete_query(&path) {
                    Ok(()) => {
                        if let Some(index) = self.sql.tab_of(&path) {
                            self.sql.close_tab(index);
                        }
                        self.refresh_sql_library();
                        self.status = format!("Borrada {label}");
                    }
                    Err(err) => self.status = format!("No se pudo borrar: {err}"),
                }
            }
            SqlPromptKind::ConfirmDeleteEnvironment {
                connection_dir,
                name,
                label,
            } => match sql_studio::delete_environment(&connection_dir, &name) {
                Ok(()) => {
                    let key = studio::collection_env_key(&connection_dir);
                    if self.config.sql_environments.get(&key).map(String::as_str)
                        == Some(name.as_str())
                    {
                        self.config.sql_environments.remove(&key);
                        self.config.save()?;
                    }
                    self.refresh_sql_library();
                    self.status = format!("Borrado {label}");
                }
                Err(err) => self.status = format!("No se pudo borrar: {err}"),
            },
        }
        Ok(())
    }

    fn run_sql_query(&mut self) {
        if self.sql.tab().in_flight.is_some() {
            self.status = String::from("Ya hay una consulta SQL en curso");
            return;
        }
        let Some(connection_path) = self.sql.tab().active_connection.clone() else {
            self.status = String::from("Elegi una conexion en el arbol (Enter)");
            return;
        };
        let Some(connection) = self
            .sql
            .connections
            .iter()
            .find(|connection| connection.path == connection_path)
        else {
            return;
        };
        let Some((env_name, engine, conn_value)) =
            resolve_sql_environment(connection, &self.config.sql_environments)
        else {
            self.status =
                String::from("Elegi un entorno en el arbol (Enter), o crea uno con Shift+E");
            return;
        };
        let read_only = connection
            .environments
            .iter()
            .any(|entry| entry.name == env_name && entry.read_only);
        let query = self.sql.tab().query_input.text().trim().to_string();
        if query.is_empty() {
            self.status = String::from("Escribi una consulta SQL");
            return;
        }
        if let Some(loaded) = self.sql.tab().loaded_query.clone() {
            if let Err(err) = sql_studio::write_query(&loaded, self.sql.tab().query_input.text()) {
                self.status = format!("No se pudo guardar la query: {err}");
                return;
            }
        }
        self.sql.tab_mut().loaded_query_snapshot = self.sql.tab().query_input.text().to_string();
        self.sql.tab_mut().last_run_engine = engine;
        self.sql.tab_mut().last_run_query = query.clone();
        self.sql.tab_mut().last_run_db_path = conn_value.clone();
        self.sql.tab_mut().last_run_read_only = read_only;
        let shown = query.split_whitespace().collect::<Vec<_>>().join(" ");
        self.status = format!("Ejecutando en [{env_name}]: {shown}");
        self.sql.tab_mut().in_flight =
            Some(sql::spawn_query(engine, conn_value, query, 0, read_only));
        self.sql.focus = SqlFocus::Results;
    }

    /// Whether the next query would run in read-only mode.
    pub fn sql_read_only(&self) -> bool {
        let Some(index) = self.sql.active_index() else {
            return false;
        };
        let connection = &self.sql.connections[index];
        resolve_sql_environment(connection, &self.config.sql_environments).is_some_and(
            |(name, _, _)| {
                let mut environments = connection.environments.iter();
                environments.any(|entry| entry.name == name && entry.read_only)
            },
        )
    }

    pub fn sql_busy(&self) -> bool {
        self.sql.tabs.iter().any(|tab| tab.in_flight.is_some())
            || self.sql.schema_in_flight.is_some()
            || self
                .sql
                .form
                .as_ref()
                .is_some_and(|form| matches!(form.test, Some(SqlFormTest::Running(_))))
    }

    /// Collects the result of the query on the wire once it is done. Called
    /// on every tick of the UI loop, mirroring `poll_http`.
    pub fn poll_sql(&mut self) {
        self.poll_sql_schema();
        self.poll_sql_form_test();
        for index in 0..self.sql.tabs.len() {
            let tab = &mut self.sql.tabs[index];
            let Some(result) = tab.in_flight.as_ref().and_then(sql::InFlight::try_finish) else {
                continue;
            };
            tab.in_flight = None;
            // The status speaks of what is on screen.
            if self.sql.active && index == self.sql.current {
                self.status = sql_result_status(&result);
            }
            let tab = &mut self.sql.tabs[index];
            tab.grid.reset();
            tab.result = Some(result);
        }
    }

    /// Collects the form's "probar conexion" result once its worker is done.
    fn poll_sql_form_test(&mut self) {
        let Some(form) = self.sql.form.as_mut() else {
            return;
        };
        let Some(SqlFormTest::Running(in_flight)) = form.test.as_ref() else {
            return;
        };
        let Some(result) = in_flight.try_finish() else {
            return;
        };
        form.test = Some(match result {
            Ok(message) => SqlFormTest::Passed(message),
            Err(err) => SqlFormTest::Failed(err),
        });
    }

    /// Collects a schema load (table/column listing) once its worker is
    /// done, mirroring `poll_sql`'s shape for queries.
    fn poll_sql_schema(&mut self) {
        let Some((ci, in_flight)) = self.sql.schema_in_flight.as_ref() else {
            return;
        };
        let Some(result) = in_flight.try_finish() else {
            return;
        };
        let ci = *ci;
        self.sql.schema_in_flight = None;
        match result {
            Ok(tables) => {
                self.status = format!("{} tabla(s) cargadas", tables.len());
                self.sql.set_tables(ci, tables);
                // They may have been requested by typing in the query.
                if self.sql.focus == SqlFocus::Query && self.sql.active_index() == Some(ci) {
                    self.sql.suggest(false);
                }
            }
            Err(err) => {
                self.status = format!("No se pudo cargar el esquema: {err}");
                if let Some(connection) = self.sql.connections.get_mut(ci) {
                    connection.tables_expanded = false;
                    connection.tables_error = Some(err);
                }
            }
        }
    }

    /// Keys of the focused response pane. Returns false so everything else
    /// (Tab, Shift+S, `:`, Esc, ...) falls through to the regular bindings.
    fn handle_response_key(&mut self, key: KeyEvent) -> Result<bool> {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char(',') => self.scroll_response(-1),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('.') => self.scroll_response(1),
            KeyCode::PageUp => self.scroll_response(-20),
            KeyCode::PageDown => self.scroll_response(20),
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('[') => self.move_response_tab(-1),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(']') => self.move_response_tab(1),
            KeyCode::Char('y') => self.copy_response_body()?,
            KeyCode::Char('Y') => {
                self.status = String::from("En la response, y copia el body completo");
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Lines of the active response tab, used to clamp scrolling.
    pub fn response_line_count(&self) -> usize {
        let Some(response) = self.current_http_response() else {
            return 0;
        };
        match self.http.response_tab {
            ResponseTab::Body => response.body_lines.len().max(1),
            ResponseTab::Headers => response.headers.len().max(1),
            ResponseTab::Info => 8,
        }
    }

    fn scroll_response(&mut self, delta: isize) {
        let max_scroll = self.response_line_count().saturating_sub(1) as isize;
        self.http.response_scroll =
            (self.http.response_scroll as isize + delta).clamp(0, max_scroll) as usize;
    }

    fn move_response_tab(&mut self, delta: isize) {
        let index = RESPONSE_TABS
            .iter()
            .position(|tab| *tab == self.http.response_tab)
            .unwrap_or(0) as isize;
        let next = (index + delta).rem_euclid(RESPONSE_TABS.len() as isize) as usize;
        self.http.response_tab = RESPONSE_TABS[next];
        self.http.response_scroll = 0;
    }

    fn copy_response_body(&mut self) -> Result<()> {
        let Some(body) = self
            .current_http_response()
            .map(|response| response.body_text.clone())
        else {
            self.status = String::from("Todavia no hay response: Shift+S para enviar");
            return Ok(());
        };
        if body.is_empty() {
            self.status = String::from("La response no tiene body de texto");
            return Ok(());
        }
        self.status = if clipboard::set(&body, false) {
            format!("Body copiado ({})", http::format_size(body.len()))
        } else {
            String::from("No se pudo acceder al portapapeles")
        };
        Ok(())
    }

    fn handle_studio_key(&mut self, key: KeyEvent) -> Result<()> {
        if self.studio.save_prompt {
            return self.handle_save_prompt_key(key);
        }
        if self.studio.confirm_delete {
            return self.handle_studio_delete_key(key);
        }
        if self.studio.prompt.is_some() {
            return self.handle_studio_prompt_key(key);
        }
        if self.studio.starter {
            return self.handle_studio_starter_key(key);
        }
        if self.studio.filtering {
            return self.handle_studio_filter_key(key);
        }
        if self.studio.env_open {
            if self.studio.env_editing {
                return self.handle_env_edit_key(key);
            }
            return self.handle_env_key(key);
        }
        if self.studio.nav.editing {
            return self.handle_studio_edit_key(key);
        }
        if key.code != KeyCode::Esc {
            self.studio.exit_armed = false;
        }

        // A focused text cell takes letters, so typing a URL cannot fire `n`.
        if let KeyCode::Char(ch) = key.code {
            if self.editor_accepts_typing(ch) {
                self.studio.begin_typing(ch);
                return Ok(());
            }
        }

        match key.code {
            KeyCode::Esc => {
                if self.studio.exit_armed {
                    self.request_studio_leave(studio::StudioLeave::Close)?;
                } else {
                    self.studio.exit_armed = true;
                    self.status = String::from("Esc de nuevo para salir del estudio");
                }
            }
            KeyCode::Tab => self.request_studio_leave(studio::StudioLeave::CyclePanel(false))?,
            KeyCode::BackTab => self.request_studio_leave(studio::StudioLeave::CyclePanel(true))?,
            KeyCode::Char('?') => self.toggle_help(),
            KeyCode::Char('S') => self.studio_send()?,
            KeyCode::Char('e') if !self.studio.nav.editing => self.open_http_env_picker()?,
            KeyCode::Char('E') => self.studio_edit_raw()?,
            KeyCode::Char('/') if self.studio.panel == StudioPanel::Collection => {
                self.studio.filtering = true;
                self.studio.filter.clear();
                self.studio.tree_cursor = 0;
                self.status = String::from("Buscar collection o request");
            }
            KeyCode::Char('c') if self.studio.panel == StudioPanel::Collection => {
                self.studio_begin_prompt(StudioPrompt::NewCollection);
            }
            KeyCode::Char('C') if self.studio.panel == StudioPanel::Collection => {
                self.studio_begin_prompt(StudioPrompt::NewCollectionExample);
            }
            KeyCode::Char('n') if !self.typing_in_editor() => {
                self.studio_begin_prompt(StudioPrompt::NewRequest);
            }
            KeyCode::Char('r') if !self.typing_in_editor() && self.tree_targets_collection() => {
                self.studio_begin_prompt(StudioPrompt::RenameCollection);
            }
            KeyCode::Char('r') if !self.typing_in_editor() => {
                self.studio_begin_prompt(StudioPrompt::Rename);
            }
            KeyCode::Char('y') if self.studio.panel == StudioPanel::Response => {
                self.copy_response_body()?
            }
            KeyCode::Char('y') if !self.typing_in_editor() && self.tree_targets_collection() => {
                self.studio_duplicate_collection()?
            }
            KeyCode::Char('y') if !self.typing_in_editor() => self.studio_duplicate()?,
            KeyCode::Char('x') if !self.typing_in_editor() && self.tree_targets_collection() => {
                self.studio.delete_collection = true;
                self.studio.confirm_delete = true;
            }
            KeyCode::Char('x') if !self.typing_in_editor() => {
                self.studio.delete_collection = false;
                if self.studio.draft.is_some() {
                    self.studio.confirm_delete = true;
                } else {
                    self.status = String::from("No hay request para borrar");
                }
            }
            KeyCode::Char('m') if !self.typing_in_editor() => {
                self.studio.cycle_method();
            }
            KeyCode::Char('+')
                if self.studio.panel == StudioPanel::Editor && !self.typing_in_editor() =>
            {
                if self.studio.add_row() {
                    self.status = String::from("Fila nueva");
                } else {
                    self.status = String::from("Esta pestaña no tiene filas");
                }
            }
            KeyCode::Char('-')
                if self.studio.panel == StudioPanel::Editor && !self.typing_in_editor() =>
            {
                if !self.studio.remove_row() {
                    self.status = String::from("Nada que quitar");
                }
            }
            KeyCode::Char('[') => self.studio_switch_section(-1),
            KeyCode::Char(']') => self.studio_switch_section(1),
            KeyCode::Char('h') | KeyCode::Left if self.studio.panel == StudioPanel::Editor => {
                if self.studio.move_horizontal(-1) {
                    self.studio.mark_dirty();
                }
            }
            KeyCode::Char('l') | KeyCode::Right if self.studio.panel == StudioPanel::Editor => {
                if self.studio.move_horizontal(1) {
                    self.studio.mark_dirty();
                }
            }
            KeyCode::Char('h') | KeyCode::Left if self.studio.panel == StudioPanel::Collection => {
                self.request_studio_leave(studio::StudioLeave::TreeParent)?;
            }
            KeyCode::Char('l') | KeyCode::Right if self.studio.panel == StudioPanel::Collection => {
                self.request_studio_leave(studio::StudioLeave::TreeOpen)?;
            }
            KeyCode::Up | KeyCode::Char('k') if self.studio.panel == StudioPanel::Collection => {
                self.request_studio_leave(studio::StudioLeave::MoveTree(-1))?;
            }
            KeyCode::Down | KeyCode::Char('j') if self.studio.panel == StudioPanel::Collection => {
                self.request_studio_leave(studio::StudioLeave::MoveTree(1))?;
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char(',')
                if self.studio.panel == StudioPanel::Response =>
            {
                self.scroll_response(-1);
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('.')
                if self.studio.panel == StudioPanel::Response =>
            {
                self.scroll_response(1);
            }
            KeyCode::PageUp if self.studio.panel == StudioPanel::Response => {
                self.scroll_response(-20);
            }
            KeyCode::PageDown if self.studio.panel == StudioPanel::Response => {
                self.scroll_response(20);
            }
            KeyCode::Up | KeyCode::Char('k') if self.studio.panel == StudioPanel::Editor => {
                self.studio.move_vertical(-1);
            }
            KeyCode::Down | KeyCode::Char('j') if self.studio.panel == StudioPanel::Editor => {
                self.studio.move_vertical(1);
            }
            KeyCode::Enter if self.studio.panel == StudioPanel::Collection => {
                self.request_studio_leave(studio::StudioLeave::TreeOpen)?;
            }
            KeyCode::Enter if self.studio.panel == StudioPanel::Editor => {
                if self.studio.activate() {
                    self.studio.mark_dirty();
                }
            }
            KeyCode::Char('a' | 'A') => {}
            _ => {}
        }
        Ok(())
    }

    fn typing_in_editor(&self) -> bool {
        self.studio.panel == StudioPanel::Editor && self.studio.cursor_is_text()
    }

    fn editor_accepts_typing(&self, ch: char) -> bool {
        // hjkl keep moving. `e` opens the environment editor. Other letters
        // start editing so `n` in a URL is text.
        self.typing_in_editor()
            && !matches!(ch, 'h' | 'j' | 'k' | 'l' | '?' | 'e' | 'S' | 'E')
            && !ch.is_control()
    }

    fn studio_switch_section(&mut self, delta: isize) {
        if self.studio.panel == StudioPanel::Response {
            self.move_response_tab(delta);
        } else {
            self.studio.switch_tab(delta);
        }
    }

    fn handle_studio_filter_key(&mut self, key: KeyEvent) -> Result<()> {
        self.studio.exit_armed = false;
        match key.code {
            KeyCode::Esc => {
                self.studio.filtering = false;
                self.studio.filter.clear();
                self.studio.tree_cursor = 0;
                self.status = String::from("Busqueda cerrada");
            }
            KeyCode::Enter => {
                self.studio.filtering = false;
            }
            KeyCode::Backspace => {
                self.studio.filter.pop();
                self.studio.tree_cursor = 0;
            }
            KeyCode::Char(ch) => {
                self.studio.filter.push(ch);
                self.studio.tree_cursor = 0;
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_studio_edit_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.studio.commit_edit();
                self.flush_studio_save()?;
            }
            KeyCode::Enter if self.studio.is_multiline() => self.studio.push_newline(),
            KeyCode::Enter => {
                self.studio.commit_edit();
                self.flush_studio_save()?;
            }
            KeyCode::Backspace => self.studio.backspace(),
            KeyCode::Char('S') => self.studio_send()?,
            KeyCode::Tab => self.request_studio_leave(studio::StudioLeave::CyclePanel(false))?,
            KeyCode::BackTab => self.request_studio_leave(studio::StudioLeave::CyclePanel(true))?,
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL)
                    && !key.modifiers.contains(crossterm::event::KeyModifiers::ALT) =>
            {
                self.studio.push_char(ch);
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_studio_prompt_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.studio.prompt = None;
                self.studio.prompt_text.clear();
                self.status = String::from("Cancelado");
            }
            KeyCode::Enter => self.confirm_studio_prompt()?,
            KeyCode::Backspace => {
                self.studio.prompt_text.pop();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL) =>
            {
                self.studio.prompt_text.push(ch);
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_studio_delete_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Enter => {
                if self.studio.delete_variable {
                    self.delete_env_variable()?;
                } else if self.studio.delete_environment {
                    self.delete_selected_environment()?;
                } else if self.studio.delete_collection {
                    self.studio_delete_collection()?;
                } else {
                    self.studio_delete_selected()?;
                }
            }
            KeyCode::Esc | KeyCode::Char('x') => {
                self.studio.confirm_delete = false;
                self.studio.delete_collection = false;
                self.studio.delete_environment = false;
                self.studio.delete_variable = false;
                self.status = String::from("Borrado cancelado");
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_studio_starter_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Enter => self.create_starter_collection()?,
            KeyCode::Esc => {
                self.studio = studio::HttpStudio::default();
                self.status = String::from("Estudio HTTP cerrado");
            }
            _ => {}
        }
        Ok(())
    }

    fn open_http_studio(&mut self, pick_env: bool) -> Result<()> {
        self.json_viewer_active = false;
        let dir = studio::collections_dir(&self.config.http_collections_dir)?;
        let mut collections = studio::ensure_library(&dir)?;
        if collections.is_empty() {
            self.show_alert("No se pudo preparar la carpeta de collections");
            return Ok(());
        }
        let preferred = http::canonical_path(Path::new(&self.config.http_last_collection));
        let index = collections
            .iter()
            .position(|collection| collection.path == preferred)
            .unwrap_or(0);
        for (cursor, collection) in collections.iter_mut().enumerate() {
            collection.expanded = cursor == index;
        }
        self.studio.active = true;
        self.studio.starter = false;
        self.studio.collections_root = Some(dir);
        self.studio.collections = collections;
        self.studio.panel = StudioPanel::Editor;
        self.studio.exit_armed = false;
        self.studio.filtering = false;
        self.focus_library_collection(index, None)?;
        if pick_env {
            self.open_http_env_picker()?;
        } else {
            self.status = String::from("Estudio HTTP");
        }
        Ok(())
    }

    pub fn reopen_http_studio(&mut self, path: &Path) -> Result<()> {
        self.open_http_studio(false)?;
        let wanted = http::canonical_path(path);
        if let Some(root) = http::find_collection_root(&wanted) {
            if let Some(index) = self
                .studio
                .collections
                .iter()
                .position(|collection| collection.path == root)
            {
                self.focus_library_collection(index, Some(wanted))?;
            }
        }
        self.studio.panel = StudioPanel::Editor;
        Ok(())
    }

    fn focus_library_collection(&mut self, index: usize, request: Option<PathBuf>) -> Result<()> {
        let Some(collection) = self.studio.collections.get(index) else {
            return Ok(());
        };
        let root = collection.path.clone();
        let items = collection.requests.clone();
        let selected = request
            .as_ref()
            .and_then(|path| {
                items
                    .iter()
                    .position(|item| http::canonical_path(&item.path) == http::canonical_path(path))
            })
            .unwrap_or(0);
        self.studio.show_collection(root.clone(), items, selected);
        if request.is_some() {
            self.studio.focus_tree_on(index, Some(selected));
        } else {
            self.studio.focus_tree_on(index, Some(0));
        }
        self.activate_sole_environment(&root)?;
        self.remember_collection(&root)?;
        self.load_studio_draft()?;
        Ok(())
    }

    fn activate_sole_environment(&mut self, root: &Path) -> Result<()> {
        if studio::env_name_in(&self.config.http_environments, root).is_some() {
            return Ok(());
        }
        let (environments, _) = http::load_environments(root);
        if environments.len() == 1 {
            let key = studio::collection_env_key(root);
            self.config
                .http_environments
                .insert(key, environments[0].name.clone());
            self.config.save()?;
        }
        Ok(())
    }

    fn remember_collection(&mut self, root: &Path) -> Result<()> {
        let key = studio::collection_env_key(root);
        if self.config.http_last_collection != key {
            self.config.http_last_collection = key;
            self.config.save()?;
        }
        Ok(())
    }

    fn request_studio_leave(&mut self, leave: studio::StudioLeave) -> Result<()> {
        if self.studio.needs_save_prompt() {
            self.studio.save_prompt = true;
            self.studio.pending_leave = Some(leave);
            self.studio.exit_armed = false;
            self.status =
                String::from("Cambios sin guardar: g guardar · d descartar · Esc cancelar");
            return Ok(());
        }
        self.perform_studio_leave(leave)
    }

    fn perform_studio_leave(&mut self, leave: studio::StudioLeave) -> Result<()> {
        self.studio.save_prompt = false;
        self.studio.pending_leave = None;
        match leave {
            studio::StudioLeave::CyclePanel(backward) => self.studio.cycle_panel(backward),
            studio::StudioLeave::MoveTree(delta) => self.studio_move_tree(delta)?,
            studio::StudioLeave::Close => self.close_http_studio()?,
            studio::StudioLeave::TreeOpen => self.studio_tree_open()?,
            studio::StudioLeave::TreeParent => self.studio_tree_parent(),
            studio::StudioLeave::OpenEnv => self.open_env_editor()?,
            studio::StudioLeave::CloseEnv => self.close_env_editor(),
            studio::StudioLeave::MoveEnv(delta) => self.move_env_selection(delta)?,
        }
        Ok(())
    }

    fn handle_save_prompt_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Char('g' | 'G') => {
                let leave = self.studio.pending_leave;
                if self.studio.env_open {
                    self.commit_env_field();
                    self.flush_env_save()?;
                } else {
                    self.studio.commit_edit();
                    self.flush_studio_save()?;
                }
                if let Some(leave) = leave {
                    self.perform_studio_leave(leave)?;
                }
                self.status = String::from("Cambios guardados");
            }
            KeyCode::Char('d' | 'D') => {
                let leave = self.studio.pending_leave;
                self.discard_studio_changes()?;
                if let Some(leave) = leave {
                    self.perform_studio_leave(leave)?;
                }
                self.status = String::from("Cambios descartados");
            }
            KeyCode::Esc => {
                self.studio.save_prompt = false;
                self.studio.pending_leave = None;
                self.status = String::from("Seguis editando");
            }
            _ => {}
        }
        Ok(())
    }

    fn discard_studio_changes(&mut self) -> Result<()> {
        self.studio.cancel_field_edit();
        self.studio.save_prompt = false;
        self.studio.pending_leave = None;
        if self.studio.env_open {
            self.studio.env_dirty = false;
            self.studio.load_env_draft_from_selection();
            return Ok(());
        }
        let reload = self.studio.dirty;
        self.studio.dirty = false;
        self.studio.dirty_at = None;
        if reload {
            self.load_studio_draft()?;
        }
        Ok(())
    }

    fn studio_move_tree(&mut self, delta: isize) -> Result<()> {
        let Some(node) = self.studio.move_tree(delta) else {
            return Ok(());
        };
        if let studio::TreeNode::Request {
            collection,
            request,
        } = node
        {
            self.open_tree_request(collection, request)?;
        }
        Ok(())
    }

    fn open_tree_request(&mut self, collection: usize, request: usize) -> Result<()> {
        let Some(entry) = self.studio.collections.get(collection) else {
            return Ok(());
        };
        let root = entry.path.clone();
        let items = entry.requests.clone();
        let path = items.get(request).map(|item| item.path.clone());
        let changed_collection = self.studio.root.as_ref() != Some(&root);
        self.studio.show_collection(root.clone(), items, request);
        self.studio.focus_tree_on(collection, Some(request));
        if changed_collection {
            self.activate_sole_environment(&root)?;
            self.remember_collection(&root)?;
        }
        if path.is_some() {
            self.load_studio_draft()?;
        }
        Ok(())
    }

    fn studio_tree_parent(&mut self) {
        match self.studio.current_node() {
            Some(studio::TreeNode::Request { collection, .. }) => {
                self.studio.focus_tree_on(collection, None);
            }
            Some(studio::TreeNode::Collection(index))
                if self
                    .studio
                    .collections
                    .get(index)
                    .is_some_and(|collection| collection.expanded) =>
            {
                self.studio.toggle_collection(index);
            }
            Some(studio::TreeNode::Collection(_)) => {}
            None => {}
        }
    }

    fn studio_tree_open(&mut self) -> Result<()> {
        match self.studio.current_node() {
            Some(studio::TreeNode::Collection(index)) => {
                let expanded = self
                    .studio
                    .collections
                    .get(index)
                    .is_some_and(|collection| collection.expanded);
                if !expanded {
                    self.studio.toggle_collection(index);
                }
                if let Some(studio::TreeNode::Request { collection, request }) = self
                    .studio
                    .visible_nodes()
                    .into_iter()
                    .find(|node| {
                        matches!(node, studio::TreeNode::Request { collection: c, .. } if *c == index)
                    })
                {
                    self.studio.tree_cursor = self
                        .studio
                        .visible_nodes()
                        .iter()
                        .position(|node| {
                            matches!(
                                node,
                                studio::TreeNode::Request {
                                    collection: c,
                                    request: r
                                } if *c == collection && *r == request
                            )
                        })
                        .unwrap_or(self.studio.tree_cursor);
                    self.open_tree_request(collection, request)?;
                }
            }
            Some(studio::TreeNode::Request { .. }) => {
                self.studio.panel = StudioPanel::Editor;
            }
            None => {}
        }
        Ok(())
    }

    fn enter_http_studio(&mut self, root: &Path) -> Result<()> {
        let items = studio::list_requests(root);
        let preferred = self.current_file.clone();
        let selected = preferred
            .as_ref()
            .and_then(|path| items.iter().position(|item| &item.path == path))
            .unwrap_or(0);
        self.studio
            .show_collection(root.to_path_buf(), items, selected);
        self.load_studio_draft()?;
        Ok(())
    }

    fn load_studio_draft(&mut self) -> Result<()> {
        let Some(path) = self.studio.selected_item().map(|item| item.path.clone()) else {
            self.studio.draft = None;
            self.studio.load_error = None;
            return Ok(());
        };
        match studio::load_draft(&path) {
            Ok(draft) => {
                self.studio.draft = Some(draft);
                self.studio.load_error = None;
                self.studio.nav = studio::EditorNav::default();
                self.current_file = Some(path.clone());
                self.file_mtime = get_file_mtime(&path);
                self.refresh_http_view();
            }
            Err(err) => {
                self.studio.draft = None;
                self.studio.load_error = Some(format!("{err:#}"));
            }
        }
        Ok(())
    }

    fn flush_studio_save(&mut self) -> Result<()> {
        if !self.studio.active || !self.studio.dirty || self.studio.nav.editing {
            return Ok(());
        }
        let result = {
            let Some(draft) = self.studio.draft.as_mut() else {
                return Ok(());
            };
            studio::save_draft(draft)
        };
        match result {
            Ok(()) => {
                let path = self.studio.draft.as_ref().map(|draft| draft.path.clone());
                self.studio.note_saved();
                if let Some(path) = path {
                    self.file_mtime = get_file_mtime(&path);
                }
                self.sync_studio_summary();
            }
            Err(err) => {
                if self.studio.save_error.is_none() {
                    self.studio.save_error = Some(err.to_string());
                    self.show_alert(format!(
                        "No se pudo guardar el request. El cambio sigue en memoria.\n\n{err:#}"
                    ));
                }
            }
        }
        Ok(())
    }

    fn sync_studio_summary(&mut self) {
        let Some(draft) = &self.studio.draft else {
            return;
        };
        let name = draft.name.clone();
        let method = draft.method.clone();
        let path = draft.path.clone();
        if let Some(item) = self.studio.items.iter_mut().find(|item| item.path == path) {
            item.name = if name.trim().is_empty() {
                item.name.clone()
            } else {
                name
            };
            item.method = method;
        }
    }

    fn close_http_studio(&mut self) -> Result<()> {
        self.studio.commit_edit();
        self.flush_studio_save()?;
        self.studio = studio::HttpStudio::default();
        self.refresh_http_view();
        self.status = String::from("Estudio HTTP cerrado");
        Ok(())
    }

    fn studio_send(&mut self) -> Result<()> {
        self.studio.commit_edit();
        self.flush_studio_save()?;
        if self.studio.draft.is_none() {
            self.status = String::from("No hay request para enviar");
            return Ok(());
        }
        self.studio.panel = StudioPanel::Response;
        self.send_http_request()?;
        Ok(())
    }

    fn studio_edit_raw(&mut self) -> Result<()> {
        self.studio.commit_edit();
        self.flush_studio_save()?;
        let Some(path) = self.studio.draft.as_ref().map(|draft| draft.path.clone()) else {
            self.status = String::from("No hay request para editar");
            return Ok(());
        };
        self.http.session.reopen_studio = Some(path.clone());
        self.pending_external_edit = Some(path);
        self.running = false;
        self.status = format!("Relanzando mdnav despues de {}", self.config.editor);
        Ok(())
    }

    fn studio_begin_prompt(&mut self, kind: StudioPrompt) {
        if matches!(
            kind,
            StudioPrompt::NewCollection | StudioPrompt::NewCollectionExample
        ) {
            if self.studio.collections_root.is_none() {
                self.status = String::from("No hay carpeta de collections");
                return;
            }
            self.studio.prompt_text.clear();
            self.studio.prompt = Some(kind);
            return;
        }
        if kind == StudioPrompt::NewEnvironment {
            if self.studio.root.is_none() {
                self.status = String::from("No hay collection");
                return;
            }
            self.studio.prompt_text.clear();
            self.studio.prompt = Some(kind);
            return;
        }
        if kind == StudioPrompt::RenameEnvironment {
            let Some(name) = self.studio.selected_env().map(|env| env.name.clone()) else {
                self.status = String::from("Elegí un environment");
                return;
            };
            self.studio.prompt_text = name;
            self.studio.prompt = Some(kind);
            return;
        }
        if kind == StudioPrompt::RenameCollection {
            let Some(studio::TreeNode::Collection(index)) = self.studio.current_node() else {
                self.status = String::from("Ponete sobre la collection para renombrarla");
                return;
            };
            self.studio.prompt_text = self
                .studio
                .collections
                .get(index)
                .map(|collection| collection.name.clone())
                .unwrap_or_default();
            self.studio.prompt = Some(kind);
            return;
        }
        if self.studio.root.is_none() {
            self.status = String::from("No hay collection");
            return;
        }
        if kind == StudioPrompt::Rename && self.studio.draft.is_none() {
            self.status = String::from("No hay request para renombrar");
            return;
        }
        self.studio.prompt_text = if kind == StudioPrompt::Rename {
            self.studio
                .draft
                .as_ref()
                .map(|draft| draft.name.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };
        self.studio.prompt = Some(kind);
    }

    fn confirm_studio_prompt(&mut self) -> Result<()> {
        let kind = self.studio.prompt;
        let name = self.studio.prompt_text.trim().to_string();
        self.studio.prompt = None;
        self.studio.prompt_text.clear();
        if let Err(err) = studio::validate_entry_name(&name) {
            self.status = err.to_string();
            return Ok(());
        }
        self.flush_studio_save()?;
        if self.studio.env_open {
            self.commit_env_field();
            self.flush_env_save()?;
        }
        match kind {
            Some(StudioPrompt::NewCollection | StudioPrompt::NewCollectionExample) => {
                let Some(root) = self.studio.collections_root.clone() else {
                    return Ok(());
                };
                let with_example = kind == Some(StudioPrompt::NewCollectionExample);
                let path = studio::create_named_collection(&root, &name, with_example)?;
                self.reload_library_at(&path)?;
                self.status = if with_example {
                    format!("Collection creada con el GET de ejemplo: {name}")
                } else {
                    format!("Collection vacia creada: {name}")
                };
            }
            Some(StudioPrompt::NewRequest) => {
                let dir = match self.studio.current_node() {
                    Some(studio::TreeNode::Collection(index)) => self
                        .studio
                        .collections
                        .get(index)
                        .map(|collection| collection.path.clone()),
                    Some(studio::TreeNode::Request { collection, .. }) => self
                        .studio
                        .collections
                        .get(collection)
                        .map(|entry| entry.path.clone()),
                    None => self.studio.root.clone(),
                };
                let Some(dir) = dir else {
                    return Ok(());
                };
                let path = http::create_request(&dir, &name)?;
                self.studio.root = Some(dir);
                self.reload_items()?;
                self.reload_studio_list(&path)?;
                self.status = format!("Request creado: {}", display_name(&path));
            }
            Some(StudioPrompt::Rename) => {
                let Some(draft) = self.studio.draft.as_mut() else {
                    return Ok(());
                };
                let old = draft.path.clone();
                studio::rename_request(draft, &name)?;
                let new_path = self
                    .studio
                    .draft
                    .as_ref()
                    .map(|draft| draft.path.clone())
                    .unwrap_or(old.clone());
                if let Some(response) = self.http.session.responses.remove(&old) {
                    self.http
                        .session
                        .responses
                        .insert(new_path.clone(), response);
                }
                self.reload_items()?;
                self.reload_studio_list(&new_path)?;
                self.studio.note_saved();
                self.status = format!("Request renombrado: {name}");
            }
            Some(StudioPrompt::RenameCollection) => {
                let Some(studio::TreeNode::Collection(index)) = self.studio.current_node() else {
                    return Ok(());
                };
                let old = self.studio.collections[index].path.clone();
                let new_path = studio::rename_collection(&old, &name)?;
                self.retarget_collection_bookkeeping(&old, &new_path)?;
                self.reload_library_at(&new_path)?;
                self.status = format!("Collection renombrada: {name}");
            }
            Some(StudioPrompt::NewEnvironment) => {
                let Some(root) = self.studio.root.clone() else {
                    return Ok(());
                };
                let path = studio::create_environment(&root, &name)?;
                self.reload_env_files();
                self.focus_env_path(&path);
                self.studio.env_focus = studio::EnvFocus::Vars;
                self.status = format!("Environment creado: {name}");
            }
            Some(StudioPrompt::RenameEnvironment) => {
                let Some(root) = self.studio.root.clone() else {
                    return Ok(());
                };
                let Some(path) = self.studio.selected_env().map(|env| env.path.clone()) else {
                    return Ok(());
                };
                let (new_path, old_name) = studio::rename_environment(&root, &path, &name)?;
                if studio::retarget_env_name(
                    &mut self.config.http_environments,
                    &root,
                    &old_name,
                    &name,
                ) {
                    self.config.save()?;
                }
                self.reload_env_files();
                self.focus_env_path(&new_path);
                self.refresh_http_view();
                self.status = format!("Environment renombrado: {name}");
            }
            None => {}
        }
        Ok(())
    }

    fn retarget_collection_bookkeeping(&mut self, old: &Path, new: &Path) -> Result<()> {
        studio::retarget_env_key(&mut self.config.http_environments, old, new);
        let old_key = studio::collection_env_key(old);
        let new_key = studio::collection_env_key(new);
        if studio::collection_env_key(Path::new(&self.config.http_last_collection)) == old_key {
            self.config.http_last_collection = new_key;
        }
        self.retarget_response_paths(old, new);
        self.config.save()?;
        Ok(())
    }

    fn retarget_response_paths(&mut self, old_root: &Path, new_root: &Path) {
        let old_root = http::canonical_path(old_root);
        let new_root = http::canonical_path(new_root);
        let moved = std::mem::take(&mut self.http.session.responses);
        for (path, response) in moved {
            let path = http::canonical_path(&path);
            let path = path
                .strip_prefix(&old_root)
                .map_or(path.clone(), |rest| new_root.join(rest));
            self.http.session.responses.insert(path, response);
        }
    }

    fn tree_targets_collection(&self) -> bool {
        self.studio.panel == StudioPanel::Collection && self.studio.tree_on_collection()
    }

    fn studio_duplicate_collection(&mut self) -> Result<()> {
        let Some(studio::TreeNode::Collection(index)) = self.studio.current_node() else {
            self.status = String::from("Ponete sobre la collection para duplicarla");
            return Ok(());
        };
        let path = self.studio.collections[index].path.clone();
        let copy = studio::duplicate_collection(&path)?;
        self.reload_library_at(&copy)?;
        self.status = format!("Collection duplicada: {}", display_name(&copy));
        Ok(())
    }

    fn studio_delete_collection(&mut self) -> Result<()> {
        self.studio.confirm_delete = false;
        self.studio.delete_collection = false;
        let Some(studio::TreeNode::Collection(index)) = self.studio.current_node() else {
            return Ok(());
        };
        let path = self.studio.collections[index].path.clone();
        studio::delete_collection(&path)?;
        let key = studio::collection_env_key(&path);
        self.config
            .http_environments
            .retain(|existing, _| studio::collection_env_key(Path::new(existing)) != key);
        if studio::collection_env_key(Path::new(&self.config.http_last_collection)) == key {
            self.config.http_last_collection.clear();
        }
        self.config.save()?;
        self.http.session.responses.retain(|response_path, _| {
            !http::canonical_path(response_path).starts_with(http::canonical_path(&path))
        });
        self.studio.dirty = false;
        self.studio.draft = None;
        let dir = self.studio.collections_root.clone();
        if let Some(dir) = dir {
            let collections = studio::list_collections(&dir);
            self.studio.collections = collections;
            if self.studio.collections.is_empty() {
                self.studio.items.clear();
                self.studio.root = None;
                self.status = String::from("Collection borrada");
                return Ok(());
            }
            let index = index.min(self.studio.collections.len() - 1);
            self.studio.collections[index].expanded = true;
            self.focus_library_collection(index, None)?;
        }
        self.status = format!("Collection borrada: {}", display_name(&path));
        Ok(())
    }

    fn studio_duplicate(&mut self) -> Result<()> {
        self.flush_studio_save()?;
        let Some(path) = self.studio.draft.as_ref().map(|draft| draft.path.clone()) else {
            self.status = String::from("No hay request para duplicar");
            return Ok(());
        };
        let copy = studio::duplicate_request(&path)?;
        self.reload_items()?;
        self.reload_studio_list(&copy)?;
        self.status = format!("Request duplicado: {}", display_name(&copy));
        Ok(())
    }

    fn studio_delete_selected(&mut self) -> Result<()> {
        self.studio.confirm_delete = false;
        let Some(path) = self.studio.draft.as_ref().map(|draft| draft.path.clone()) else {
            return Ok(());
        };
        studio::delete_request(&path)?;
        self.http.session.responses.remove(&path);
        self.studio.dirty = false;
        self.studio.draft = None;
        let next = self.studio.selected;
        self.reload_items()?;
        let root = self.studio.root.clone();
        if let Some(root) = root {
            let items = studio::list_requests(&root);
            let selected = next.min(items.len().saturating_sub(1));
            self.studio.show_collection(root, items, selected);
            // show_collection resets the panel; keep the user in the list.
            self.studio.panel = StudioPanel::Collection;
            self.load_studio_draft()?;
        }
        self.status = format!("Request borrado: {}", display_name(&path));
        Ok(())
    }

    fn reload_studio_list(&mut self, select: &Path) -> Result<()> {
        let Some(root) = self.studio.root.clone() else {
            return Ok(());
        };
        let items = studio::list_requests(&root);
        let selected = items
            .iter()
            .position(|item| http::canonical_path(&item.path) == http::canonical_path(select))
            .unwrap_or(0);
        let collection = self
            .studio
            .collections
            .iter()
            .position(|entry| entry.path == root);
        self.studio.show_collection(root, items, selected);
        if let Some(index) = collection {
            self.studio.focus_tree_on(index, Some(selected));
        }
        self.studio.panel = StudioPanel::Editor;
        self.load_studio_draft()?;
        Ok(())
    }

    fn reload_library_at(&mut self, select: &Path) -> Result<()> {
        let Some(dir) = self.studio.collections_root.clone() else {
            return Ok(());
        };
        let mut collections = studio::list_collections(&dir);
        let wanted = http::canonical_path(select);
        let index = collections
            .iter()
            .position(|collection| collection.path == wanted)
            .unwrap_or(0);
        for (cursor, collection) in collections.iter_mut().enumerate() {
            collection.expanded = cursor == index;
        }
        self.studio.collections = collections;
        self.focus_library_collection(index, None)?;
        self.studio.panel = StudioPanel::Editor;
        Ok(())
    }

    fn create_starter_collection(&mut self) -> Result<()> {
        let Some(dir) = self.studio.starter_dir.clone() else {
            self.status = String::from("No se pudo determinar la carpeta");
            return Ok(());
        };
        let created = http::init_collection(&dir)?;
        self.expanded_dirs.insert(dir.clone());
        self.expanded_dirs.insert(dir.join("environments"));
        self.reload_items()?;
        let example = created
            .iter()
            .find(|path| path.file_name().is_some_and(|name| name == "health.yml"))
            .cloned();
        self.enter_http_studio(&dir)?;
        if let Some(example) = example {
            if let Some(index) = self
                .studio
                .items
                .iter()
                .position(|item| item.path == example)
            {
                self.studio.selected = index;
                self.load_studio_draft()?;
            }
        }
        self.studio.panel = StudioPanel::Editor;
        self.status = format!(
            "Collection de ejemplo en {} · e elige environment · S envia",
            display_name(&dir)
        );
        Ok(())
    }

    /// The collection the HTTP actions apply to: the studio's, the open
    /// request's, or the one containing the selected tree item.
    fn current_collection_root(&self) -> Option<PathBuf> {
        if self.studio.active {
            if let Some(root) = &self.studio.root {
                return Some(root.clone());
            }
        }
        if let Some(view) = &self.http.view {
            return Some(view.collection_root.clone());
        }
        self.selected_item_path()
            .and_then(|path| http::find_collection_root(&path))
    }

    fn open_http_env_picker(&mut self) -> Result<()> {
        if self.studio.env_open {
            return Ok(());
        }
        if !self.studio.active {
            self.show_alert("No hay collection. En :@http, Enter crea una de ejemplo.");
            return Ok(());
        }
        self.request_studio_leave(studio::StudioLeave::OpenEnv)
    }

    fn open_env_editor(&mut self) -> Result<()> {
        let Some(root) = self.current_collection_root() else {
            self.show_alert("No hay collection. En :@http, Enter crea una de ejemplo.");
            return Ok(());
        };
        if self.studio.root.is_none() {
            self.studio.root = Some(root.clone());
        }
        let (environments, errors) = http::load_environments(&root);
        let active = self.active_environment_name(&root);
        let slot = active
            .as_ref()
            .and_then(|name| environments.iter().position(|env| &env.name == name))
            .map(|index| index + 1)
            .unwrap_or(0);
        self.studio.env_files = environments;
        self.studio.env_slot = slot;
        self.studio.env_focus = studio::EnvFocus::List;
        self.studio.env_open = true;
        self.studio.exit_armed = false;
        self.studio.load_env_draft_from_selection();
        self.refresh_http_view();
        self.status = if errors.is_empty() {
            String::from("Environments: n crea, Enter activa")
        } else {
            format!("Environments: {}", errors.join(" | "))
        };
        Ok(())
    }

    fn close_env_editor(&mut self) {
        self.studio.env_open = false;
        self.studio.env_editing = false;
        self.studio.env_buffer.clear();
        self.studio.env_dirty = false;
        self.studio.delete_environment = false;
        self.studio.delete_variable = false;
        self.status = String::from("Editor de environments cerrado");
    }

    fn move_env_selection(&mut self, delta: isize) -> Result<()> {
        if !self.studio.move_env_slot(delta) {
            return Ok(());
        }
        self.studio.load_env_draft_from_selection();
        Ok(())
    }

    fn handle_env_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.code != KeyCode::Esc {
            self.studio.exit_armed = false;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab => {
                self.request_studio_leave(studio::StudioLeave::CloseEnv)?;
            }
            KeyCode::Char('S') => {
                self.flush_env_save()?;
                self.studio_send()?;
            }
            KeyCode::Char('n') => self.env_create(),
            KeyCode::Char('r') => self.env_rename(),
            KeyCode::Char('y') => self.env_duplicate()?,
            KeyCode::Char('x') => self.env_delete_prompt(),
            KeyCode::Char('l') | KeyCode::Right
                if self.studio.env_focus == studio::EnvFocus::List =>
            {
                if self.studio.env_draft.is_some() {
                    self.studio.env_focus = studio::EnvFocus::Vars;
                }
            }
            KeyCode::Char('h') | KeyCode::Left
                if self.studio.env_focus == studio::EnvFocus::Vars =>
            {
                self.studio.move_env_col(-1);
            }
            KeyCode::Char('l') | KeyCode::Right
                if self.studio.env_focus == studio::EnvFocus::Vars =>
            {
                self.studio.move_env_col(1);
            }
            KeyCode::Up | KeyCode::Char('k') if self.studio.env_focus == studio::EnvFocus::List => {
                self.request_studio_leave(studio::StudioLeave::MoveEnv(-1))?;
            }
            KeyCode::Down | KeyCode::Char('j')
                if self.studio.env_focus == studio::EnvFocus::List =>
            {
                self.request_studio_leave(studio::StudioLeave::MoveEnv(1))?;
            }
            KeyCode::Up | KeyCode::Char('k') if self.studio.env_focus == studio::EnvFocus::Vars => {
                self.move_env_row(-1);
            }
            KeyCode::Down | KeyCode::Char('j')
                if self.studio.env_focus == studio::EnvFocus::Vars =>
            {
                self.move_env_row(1);
            }
            KeyCode::Enter if self.studio.env_focus == studio::EnvFocus::List => {
                self.activate_selected_environment()?;
            }
            KeyCode::Enter if self.studio.env_focus == studio::EnvFocus::Vars => {
                self.activate_env_cell()?;
            }
            KeyCode::Char('s') if self.studio.env_focus == studio::EnvFocus::Vars => {
                self.toggle_env_secret()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_env_edit_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                self.commit_env_field();
                self.flush_env_save()?;
            }
            KeyCode::Backspace => {
                self.studio.env_buffer.pop();
            }
            KeyCode::Char('S') => {
                self.commit_env_field();
                self.flush_env_save()?;
                self.studio_send()?;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.request_studio_leave(studio::StudioLeave::CloseEnv)?;
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL)
                    && !key.modifiers.contains(crossterm::event::KeyModifiers::ALT) =>
            {
                self.studio.env_buffer.push(ch);
            }
            _ => {}
        }
        Ok(())
    }

    fn move_env_row(&mut self, delta: isize) {
        let len = self
            .studio
            .env_draft
            .as_ref()
            .map(|draft| draft.variables.len())
            .unwrap_or(0);
        if len == 0 {
            return;
        }
        let last = len as isize - 1;
        self.studio.env_row = (self.studio.env_row as isize + delta).clamp(0, last) as usize;
    }

    fn env_create(&mut self) {
        if self.studio.env_focus == studio::EnvFocus::Vars {
            if self.studio.env_draft.is_none() {
                self.status = String::from("Elegí un environment");
                return;
            }
            if let Some(draft) = self.studio.env_draft.as_mut() {
                let row = draft.add_variable();
                self.studio.env_row = row;
                self.studio.env_col = studio::EnvCol::Name;
                self.studio.env_buffer.clear();
                self.studio.env_editing = true;
                self.studio.env_dirty = true;
            }
            return;
        }
        self.studio_begin_prompt(StudioPrompt::NewEnvironment);
    }

    fn env_rename(&mut self) {
        if self.studio.env_focus == studio::EnvFocus::Vars {
            let Some(name) = self
                .studio
                .env_draft
                .as_ref()
                .and_then(|draft| draft.variables.get(self.studio.env_row))
                .map(|variable| variable.name.clone())
            else {
                self.status = String::from("No hay variable para renombrar");
                return;
            };
            self.studio.env_col = studio::EnvCol::Name;
            self.studio.env_buffer = name;
            self.studio.env_editing = true;
            return;
        }
        if self.studio.env_on_none() {
            self.status = String::from("Elegí un environment");
            return;
        }
        self.studio_begin_prompt(StudioPrompt::RenameEnvironment);
    }

    fn env_duplicate(&mut self) -> Result<()> {
        if self.studio.env_focus == studio::EnvFocus::Vars {
            let row = self.studio.env_row;
            let Some(draft) = self.studio.env_draft.as_mut() else {
                self.status = String::from("Elegí un environment");
                return Ok(());
            };
            if let Some(index) = draft.duplicate_variable(row) {
                self.studio.env_row = index;
                self.studio.env_dirty = true;
                self.status = String::from("Variable duplicada");
            } else {
                self.status = String::from("No hay variable para duplicar");
            }
            return Ok(());
        }
        if self.studio.env_on_none() {
            self.status = String::from("Elegí un environment");
            return Ok(());
        }
        self.commit_env_field();
        self.flush_env_save()?;
        let Some(path) = self.studio.selected_env().map(|env| env.path.clone()) else {
            return Ok(());
        };
        let Some(root) = self.studio.root.clone() else {
            return Ok(());
        };
        let copy = studio::duplicate_environment(&root, &path)?;
        self.reload_env_files();
        self.focus_env_path(&copy);
        self.status = String::from("Environment duplicado");
        Ok(())
    }

    fn env_delete_prompt(&mut self) {
        if self.studio.env_focus == studio::EnvFocus::Vars {
            let exists = self
                .studio
                .env_draft
                .as_ref()
                .is_some_and(|draft| !draft.variables.is_empty());
            if !exists {
                self.status = String::from("No hay variable para borrar");
                return;
            }
            self.studio.delete_variable = true;
            self.studio.delete_environment = false;
            self.studio.delete_collection = false;
            self.studio.confirm_delete = true;
            return;
        }
        if self.studio.env_on_none() {
            self.status = String::from("Elegí un environment");
            return;
        }
        self.studio.delete_environment = true;
        self.studio.delete_variable = false;
        self.studio.delete_collection = false;
        self.studio.confirm_delete = true;
    }

    fn activate_env_cell(&mut self) -> Result<()> {
        let Some(draft) = self.studio.env_draft.as_ref() else {
            return Ok(());
        };
        if draft.variables.is_empty() {
            self.status = String::from("n agrega una variable");
            return Ok(());
        }
        let row = self.studio.env_row.min(draft.variables.len() - 1);
        self.studio.env_row = row;
        match self.studio.env_col {
            studio::EnvCol::Enabled => {
                if self
                    .studio
                    .env_draft
                    .as_mut()
                    .is_some_and(|draft| draft.toggle_enabled(row))
                {
                    self.studio.env_dirty = true;
                }
            }
            studio::EnvCol::Secret => self.toggle_env_secret()?,
            studio::EnvCol::Name | studio::EnvCol::Value => {
                let secret = self.studio.env_col == studio::EnvCol::Value
                    && draft
                        .variables
                        .get(row)
                        .is_some_and(|variable| variable.secret);
                let text = if secret {
                    String::new()
                } else {
                    draft
                        .variables
                        .get(row)
                        .map(|variable| {
                            if self.studio.env_col == studio::EnvCol::Name {
                                variable.name.clone()
                            } else {
                                variable.value.clone()
                            }
                        })
                        .unwrap_or_default()
                };
                self.studio.env_buffer = text;
                self.studio.env_editing = true;
            }
        }
        Ok(())
    }

    fn toggle_env_secret(&mut self) -> Result<()> {
        let Some(root) = self.studio.root.clone() else {
            return Ok(());
        };
        let dotenv = http::read_dotenv(&root);
        let row = self.studio.env_row;
        if self
            .studio
            .env_draft
            .as_mut()
            .is_some_and(|draft| draft.toggle_secret(row, &dotenv))
        {
            self.studio.env_dirty = true;
        }
        Ok(())
    }

    fn commit_env_field(&mut self) -> bool {
        if !self.studio.env_editing {
            return false;
        }
        let buffer = std::mem::take(&mut self.studio.env_buffer);
        let row = self.studio.env_row;
        let col = self.studio.env_col;
        self.studio.env_editing = false;
        let Some(draft) = self.studio.env_draft.as_mut() else {
            return false;
        };
        let changed = match col {
            studio::EnvCol::Name => draft.set_name(row, &buffer),
            studio::EnvCol::Value => draft.set_value(row, &buffer),
            _ => false,
        };
        if changed {
            self.studio.env_dirty = true;
        }
        changed
    }

    fn flush_env_save(&mut self) -> Result<()> {
        if !self.studio.env_open || !self.studio.env_dirty {
            return Ok(());
        }
        let Some(root) = self.studio.root.clone() else {
            return Ok(());
        };
        let Some(draft) = self.studio.env_draft.clone() else {
            return Ok(());
        };
        if let Err(err) = studio::save_env_draft(&root, &draft) {
            self.show_alert(format!(
                "No se pudo guardar el environment. El cambio sigue en memoria.\n\n{err:#}"
            ));
            return Ok(());
        }
        let path = draft.path.clone();
        let row = self.studio.env_row;
        let col = self.studio.env_col;
        let focus = self.studio.env_focus;
        self.reload_env_files();
        self.focus_env_path(&path);
        let len = self
            .studio
            .env_draft
            .as_ref()
            .map(|draft| draft.variables.len())
            .unwrap_or(0);
        if len > 0 {
            self.studio.env_row = row.min(len - 1);
        }
        self.studio.env_col = col;
        self.studio.env_focus = focus;
        self.refresh_http_view();
        Ok(())
    }

    fn reload_env_files(&mut self) {
        let Some(root) = self.studio.root.clone() else {
            return;
        };
        let (environments, _) = http::load_environments(&root);
        self.studio.env_files = environments;
    }

    fn focus_env_path(&mut self, path: &Path) {
        if let Some(index) = self
            .studio
            .env_files
            .iter()
            .position(|env| http::canonical_path(&env.path) == http::canonical_path(path))
        {
            self.studio.env_slot = index + 1;
        }
        self.studio.load_env_draft_from_selection();
    }

    fn activate_selected_environment(&mut self) -> Result<()> {
        let Some(root) = self.studio.root.clone() else {
            return Ok(());
        };
        let key = studio::collection_env_key(&root);
        let choice = self.studio.selected_env().map(|env| env.name.clone());
        self.config
            .http_environments
            .retain(|existing, _| studio::collection_env_key(Path::new(existing)) != key);
        if let Some(name) = &choice {
            self.config.http_environments.insert(key, name.clone());
        }
        self.config.save()?;
        self.refresh_http_view();
        self.status = match choice {
            Some(name) => format!("Environment activo: {name}"),
            None => String::from("Sin environment"),
        };
        Ok(())
    }

    fn delete_env_variable(&mut self) -> Result<()> {
        self.studio.confirm_delete = false;
        self.studio.delete_variable = false;
        let row = self.studio.env_row;
        let removed = self
            .studio
            .env_draft
            .as_mut()
            .is_some_and(|draft| draft.remove_variable(row));
        if !removed {
            self.status = String::from("No hay variable para borrar");
            return Ok(());
        }
        let len = self
            .studio
            .env_draft
            .as_ref()
            .map(|draft| draft.variables.len())
            .unwrap_or(0);
        if len > 0 && self.studio.env_row >= len {
            self.studio.env_row = len - 1;
        }
        self.studio.env_dirty = true;
        self.flush_env_save()?;
        self.status = String::from("Variable borrada");
        Ok(())
    }

    fn delete_selected_environment(&mut self) -> Result<()> {
        self.studio.confirm_delete = false;
        self.studio.delete_environment = false;
        let Some(env) = self.studio.selected_env().cloned() else {
            return Ok(());
        };
        studio::delete_environment_file(&env.path)?;
        if let Some(root) = self.studio.root.clone() {
            if studio::clear_env_name(&mut self.config.http_environments, &root, &env.name) {
                self.config.save()?;
            }
        }
        self.reload_env_files();
        if self.studio.env_slot >= self.studio.env_slot_count() {
            self.studio.env_slot = self.studio.env_slot_count().saturating_sub(1);
        }
        self.studio.load_env_draft_from_selection();
        self.refresh_http_view();
        self.status = format!("Environment borrado: {}", env.name);
        Ok(())
    }

    /// Postman import stays in the crate for the later hub. Phase 1 does not
    /// expose it: collections are created and edited from `:@http`.
    #[allow(dead_code)]
    fn import_postman_selected(&mut self) -> Result<()> {
        let Some(source) = self.action_target_path().filter(|path| path.is_file()) else {
            self.show_alert("Selecciona en el arbol el JSON exportado de Postman");
            return Ok(());
        };
        let is_json = source
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if !is_json {
            self.show_alert("import espera el .json exportado de Postman");
            return Ok(());
        }

        let summary = postman::import(&source)?;
        if summary.dest.is_dir() {
            self.expanded_dirs.insert(summary.dest.clone());
        }
        self.restore_path_focus(&summary.dest)?;

        let mut message = if summary.environments > 0 {
            format!(
                "Environment importado: {}",
                self.relative_label(&summary.dest)
            )
        } else {
            format!(
                "Collection importada en {}\n\n{} request(s), {} folder(s)",
                self.relative_label(&summary.dest),
                summary.requests,
                summary.folders
            )
        };
        if !summary.warnings.is_empty() {
            message.push_str("\n\n");
            message.push_str(
                &summary
                    .warnings
                    .iter()
                    .map(|warning| format!("⚠ {warning}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        self.show_alert(message);
        Ok(())
    }

    // ── Git ───────────────────────────────────────────────────────────────────

    fn open_git(&mut self) {
        if !self.git_available {
            self.status = String::from("git no está disponible en PATH");
            self.overlay = Overlay::None;
            return;
        }
        self.git_cursor = 0;
        self.git_state = GitState::CommandList;
        self.git_output.clear();
        self.git_output_scroll = 0;
        self.overlay = Overlay::Git;
        self.status = String::from("Git: elige un comando");
    }

    pub fn git_commands() -> &'static [(&'static str, &'static str, &'static [&'static str])] {
        &[
            ("status", "git status", &["status"] as &[&str]),
            ("log", "git log --oneline -20", &["log", "--oneline", "-20"]),
            ("diff", "git diff", &["diff"]),
            ("add .", "git add .", &["add", "."]),
            ("commit", "git commit (pide mensaje)", &[]),
            ("pull", "git pull", &["pull"]),
            ("push", "git push", &["push"]),
            ("branch", "git branch", &["branch"]),
            ("stash", "git stash", &["stash"]),
            ("stash pop", "git stash pop", &["stash", "pop"]),
        ]
    }

    fn move_git_cursor(&mut self, delta: isize) {
        let n = Self::git_commands().len() as isize;
        self.git_cursor = ((self.git_cursor as isize + delta).rem_euclid(n)) as usize;
    }

    fn run_git_command(&mut self) {
        let cmds = Self::git_commands();
        let Some(&(name, _, args)) = cmds.get(self.git_cursor) else {
            return;
        };
        if name == "commit" {
            self.git_commit_input.clear();
            self.git_state = GitState::CommitInput;
            self.status = String::from("Mensaje de commit: (Enter para confirmar)");
            return;
        }
        let work_dir = self.root.clone();
        match Command::new("git")
            .args(args)
            .current_dir(&work_dir)
            .output()
        {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                let combined = if stderr.trim().is_empty() {
                    stdout
                } else if stdout.trim().is_empty() {
                    stderr
                } else {
                    format!("{stdout}\n{stderr}")
                };
                self.git_output = vec![format!("Completed: git {name} ({})", output.status)];
                self.git_output
                    .extend(combined.lines().map(|l| l.to_string()));
                if self.git_output.is_empty() {
                    self.git_output = vec![String::from("(sin salida)")];
                }
                self.git_output_scroll = 0;
                self.git_state = GitState::Output;
                self.status = format!("git {name}  (Esc para volver)");
                self.refresh_git_status_cache();
            }
            Err(e) => {
                self.status = format!("Error ejecutando git: {e}");
            }
        }
    }

    fn run_git_commit(&mut self) {
        let msg = self.git_commit_input.trim().to_string();
        if msg.is_empty() {
            self.status = String::from("Mensaje vacío, commit cancelado");
            self.git_state = GitState::CommandList;
            return;
        }
        let work_dir = self.root.clone();
        match Command::new("git")
            .args(["commit", "-m", &msg])
            .current_dir(&work_dir)
            .output()
        {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                let combined = if stderr.trim().is_empty() {
                    stdout
                } else {
                    format!("{stdout}\n{stderr}")
                };
                self.git_output = vec![format!("Completed: git commit ({})", output.status)];
                self.git_output
                    .extend(combined.lines().map(|l| l.to_string()));
                if self.git_output.is_empty() {
                    self.git_output = vec![String::from("(sin salida)")];
                }
                self.git_output_scroll = 0;
                self.git_commit_input.clear();
                self.git_state = GitState::Output;
                self.status = String::from("git commit  (Esc para volver)");
                self.refresh_git_status_cache();
            }
            Err(e) => {
                self.status = format!("Error en commit: {e}");
                self.git_state = GitState::CommandList;
            }
        }
    }

    fn update_search_results(&mut self) {
        let query = self.search_query.to_lowercase();
        self.search_results = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.name.to_lowercase().contains(&query))
            .map(|(i, _)| i)
            .collect();
        self.search_cursor = 0;
        self.status = format!(
            "Buscar: \"{}\" — {} resultado(s)",
            self.search_query,
            self.search_results.len()
        );
    }

    fn move_search_cursor(&mut self, delta: isize) {
        if self.search_results.is_empty() {
            return;
        }
        let n = self.search_results.len() as isize;
        self.search_cursor = ((self.search_cursor as isize + delta).rem_euclid(n)) as usize;
    }

    fn confirm_search(&mut self) {
        if let Some(&item_index) = self.search_results.get(self.search_cursor) {
            self.selected_index = item_index;
            self.focus = Focus::Tree;
        }
        self.close_search();
    }

    fn close_search(&mut self) {
        self.search_query.clear();
        self.search_results.clear();
        self.overlay = Overlay::None;
        self.status = String::from("Busqueda cerrada");
    }

    // ── Move / copy destination picker ──────────────────────────────────────────

    fn open_dest_picker(&mut self, kind: FileOpKind) {
        let Some(source) = self.action_target_path() else {
            self.status = String::from("No hay item para mover o copiar");
            return;
        };
        self.file_op_kind = Some(kind);
        self.file_op_source = Some(source);
        self.picker_expanded.clear();
        self.picker_cursor = 0;
        self.overlay = Overlay::DestPicker;
        if let Err(e) = self.rebuild_picker_dirs() {
            self.close_dest_picker(&format!("No se pudo listar carpetas: {e}"));
            return;
        }
        self.update_picker_status();
    }

    /// Rebuilds the visible directory list from the current expansion state,
    /// keeping the cursor on the same path when possible.
    fn rebuild_picker_dirs(&mut self) -> Result<()> {
        let current = self
            .picker_dirs
            .get(self.picker_cursor)
            .map(|item| item.path.clone());
        self.picker_dirs = collect_dir_tree(&self.root, &self.picker_expanded)?;
        self.picker_cursor = current
            .and_then(|path| self.picker_dirs.iter().position(|item| item.path == path))
            .unwrap_or(0)
            .min(self.picker_dirs.len().saturating_sub(1));
        Ok(())
    }

    fn update_picker_status(&mut self) {
        self.refresh_picker_preview();

        let verb = match self.file_op_kind {
            Some(FileOpKind::Copy) => "Copiar",
            _ => "Mover",
        };
        let dest = self
            .picker_dirs
            .get(self.picker_cursor)
            .map(|item| item.name.clone())
            .unwrap_or_default();

        if let Some(error) = &self.picker_preview_error {
            self.status = format!("{verb} a: {dest}  — no se puede leer: {error}");
            return;
        }

        if let Some(entry) = self.picker_preview.iter().find(|entry| entry.collides) {
            self.status = format!("{verb} a: {dest}  — ya existe \"{}\" ahi", entry.name);
            return;
        }

        self.status = format!("{verb} a: {dest}  (l/→ entrar | h/← salir | Enter confirmar)");
    }

    /// Reloads the listing of the highlighted destination so the user sees what
    /// is already inside the folder — and whether the operation would collide —
    /// before confirming.
    fn refresh_picker_preview(&mut self) {
        self.picker_preview.clear();
        self.picker_preview_total = 0;
        self.picker_preview_error = None;

        let Some(dir) = self
            .picker_dirs
            .get(self.picker_cursor)
            .map(|item| item.path.clone())
        else {
            return;
        };

        let source_name = self
            .file_op_source
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().to_string());

        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                self.picker_preview_error = Some(err.to_string());
                return;
            }
        };

        let mut rows: Vec<PickerPreviewEntry> = entries
            .flatten()
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                let collides = source_name.as_deref() == Some(name.as_str());
                PickerPreviewEntry {
                    name,
                    is_dir,
                    collides,
                }
            })
            .collect();

        rows.sort_by(|left, right| {
            (!left.is_dir)
                .cmp(&!right.is_dir)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        });

        self.picker_preview_total = rows.len();
        rows.truncate(PICKER_PREVIEW_LIMIT);
        self.picker_preview = rows;
    }

    fn move_picker_cursor(&mut self, delta: isize) {
        if self.picker_dirs.is_empty() {
            return;
        }
        let n = self.picker_dirs.len() as isize;
        self.picker_cursor = ((self.picker_cursor as isize + delta).rem_euclid(n)) as usize;
        self.update_picker_status();
    }

    fn expand_picker_dir(&mut self) {
        let Some(item) = self.picker_dirs.get(self.picker_cursor) else {
            return;
        };
        let path = item.path.clone();
        if self.picker_expanded.contains(&path) {
            // Already open: step into its first child if any.
            self.move_picker_cursor(1);
            return;
        }
        if has_subdirs(&path) {
            self.picker_expanded.insert(path);
            let _ = self.rebuild_picker_dirs();
            self.move_picker_cursor(1);
        }
    }

    fn collapse_picker_dir(&mut self) {
        let Some(item) = self.picker_dirs.get(self.picker_cursor) else {
            return;
        };
        let path = item.path.clone();
        if self.picker_expanded.contains(&path) {
            self.picker_expanded.remove(&path);
            let _ = self.rebuild_picker_dirs();
            self.update_picker_status();
        } else if let Some(parent) = path.parent().map(|p| p.to_path_buf()) {
            // Jump to the parent node when the current one is already collapsed.
            if let Some(index) = self.picker_dirs.iter().position(|it| it.path == parent) {
                self.picker_cursor = index;
                self.update_picker_status();
            }
        }
    }

    fn confirm_dest_picker(&mut self) {
        let (Some(kind), Some(source)) = (self.file_op_kind, self.file_op_source.clone()) else {
            self.close_dest_picker("Operacion cancelada");
            return;
        };
        let Some(dest_dir) = self
            .picker_dirs
            .get(self.picker_cursor)
            .map(|item| item.path.clone())
        else {
            return;
        };
        let Some(file_name) = source.file_name() else {
            self.close_dest_picker("Origen invalido");
            return;
        };
        let dest = dest_dir.join(file_name);

        if dest == source {
            self.close_dest_picker("El destino es la carpeta actual del item");
            return;
        }
        if dest.exists() {
            self.close_dest_picker("Ya existe un item con ese nombre en el destino");
            return;
        }
        // Evitar mover una carpeta dentro de si misma o de un descendiente.
        if source.is_dir() && dest_dir.starts_with(&source) {
            self.close_dest_picker("No se puede mover una carpeta dentro de si misma");
            return;
        }

        let result: Result<()> = match kind {
            FileOpKind::Move => move_path(&source, &dest),
            FileOpKind::Copy => copy_path(&source, &dest),
        };

        match result {
            Ok(()) => {
                self.last_operation = Some(match kind {
                    FileOpKind::Move => LastOperation::Moved {
                        from: source.clone(),
                        to: dest.clone(),
                    },
                    FileOpKind::Copy => LastOperation::Copied {
                        created: dest.clone(),
                    },
                });
                let _ = self.reload_items();
                if let Some(index) = self.items.iter().position(|item| item.path == dest) {
                    self.selected_index = index;
                }
                let verb = if kind == FileOpKind::Move {
                    "Movido"
                } else {
                    "Copiado"
                };
                self.close_dest_picker(&format!(
                    "{verb} a: {}  (u para deshacer)",
                    dest_dir.display()
                ));
            }
            Err(e) => {
                let verb = if kind == FileOpKind::Move {
                    "mover"
                } else {
                    "copiar"
                };
                self.close_dest_picker(&format!("Error al {verb}: {e}"));
            }
        }
    }

    fn close_dest_picker(&mut self, status: &str) {
        self.picker_dirs.clear();
        self.picker_expanded.clear();
        self.file_op_kind = None;
        self.file_op_source = None;
        self.overlay = Overlay::None;
        self.status = String::from(status);
    }
}

fn sql_result_status(result: &sql::QueryResult) -> String {
    match (&result.error, result.rows_affected) {
        (Some(err), _) => format!("Error SQL: {err}"),
        (None, Some(affected)) => {
            format!(
                "{affected} fila(s) afectada(s) · {}",
                http::format_elapsed(result.elapsed)
            )
        }
        (None, None) if result.rows.is_empty() && result.offset == 0 => {
            format!("Sin filas · {}", http::format_elapsed(result.elapsed))
        }
        (None, None) => {
            let start = result.offset + 1;
            let end = result.offset + result.rows.len();
            let more = if result.has_more {
                " · PageDown para mas"
            } else {
                ""
            };
            format!(
                "Filas {start}-{end}{more} · {}",
                http::format_elapsed(result.elapsed)
            )
        }
    }
}

/// Picks which environment a connection should run against: the one chosen
/// in `config.sql_environments`, or the sole environment if there is
/// exactly one and none has been chosen yet. Shared by running a query and
/// loading a connection's table list, so both follow the same rule.
fn resolve_sql_environment(
    connection: &sql_studio::SqlConnection,
    config_envs: &BTreeMap<String, String>,
) -> Option<(String, sql::Engine, String)> {
    if connection.environments.is_empty() {
        return None;
    }
    let env_name = studio::env_name_in(config_envs, &connection.path)
        .map(String::from)
        .or_else(|| {
            (connection.environments.len() == 1).then(|| connection.environments[0].name.clone())
        })?;
    let environment = connection
        .environments
        .iter()
        .find(|entry| entry.name == env_name)?;
    Some((env_name, connection.engine, environment.value.clone()))
}

fn git_status_label(status: GitStatusKind) -> &'static str {
    match status {
        GitStatusKind::Ignored => "ignored",
        GitStatusKind::Untracked => "untracked",
        GitStatusKind::Modified => "modified",
        GitStatusKind::Staged => "staged",
        GitStatusKind::Renamed => "renamed",
        GitStatusKind::Deleted => "deleted",
        GitStatusKind::Conflicted => "conflict",
    }
}

fn palette_aliases(name: &str) -> &'static [&'static str] {
    match name {
        "files" => &["buscar", "archivo", "search", "file"],
        "find" => &["buscar texto", "texto", "grep", "search text"],
        "grep" => &["buscar global", "buscar todos", "search all", "full text"],
        "marks" => &["bookmarks", "favoritos", "marcadores", "marks"],
        "copy" => &["copiar", "duplicar"],
        "copypath" => &["copiar ruta", "path", "ruta"],
        "delete" => &["borrar", "eliminar", "remove"],
        "edit" => &["editar", "abrir editor"],
        "git" => &["repo", "version"],
        "@http" => &["postman", "bruno", "api", "request", "rest"],
        "@jsonviewer" => &["visor", "formatear json"],
        "@sql" => &["database", "db", "base de datos", "conexiones", "query"],
        "@kp" => &["keepass", "kdbx", "claves", "passwords", "contraseñas"],
        "@notes" => &["notas", "nota", "anotar", "note"],
        "toc" => &["indice", "índice", "headings", "tabla"],
        "recent" => &["recientes", "historial", "ultimos", "últimos"],
        "@commands" => &["ayuda", "comandos", "help"],
        _ => &[],
    }
}

fn write_mermaid_temp_file(diagram: &MermaidBlock) -> Result<PathBuf> {
    let mut path = env::temp_dir();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    path.push(format!("mdnav-mermaid-{timestamp}.html"));

    let escaped_title = html_escape(&diagram.title);
    let html = format!(
        "<!doctype html>\
<html>\
<head>\
<meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>{escaped_title}</title>\
<script type=\"module\">\
import mermaid from 'https://cdn.jsdelivr.net/npm/mermaid@10/dist/mermaid.esm.min.mjs';\
mermaid.initialize({{ startOnLoad: true, theme: 'dark' }});\
</script>\
<style>\
body {{ margin: 0; padding: 24px; background: #101418; color: #e6edf3; font-family: ui-monospace, SFMono-Regular, monospace; }}\
.frame {{ max-width: 1200px; margin: 0 auto; background: #161b22; border: 1px solid #30363d; border-radius: 14px; padding: 20px; }}\
h1 {{ font-size: 18px; margin-top: 0; color: #7cc7ff; }}\
.mermaid {{ background: #0d1117; border-radius: 12px; padding: 18px; overflow: auto; }}\
</style>\
</head>\
<body>\
<div class=\"frame\">\
<h1>{escaped_title}</h1>\
<pre class=\"mermaid\">{}</pre>\
</div>\
</body>\
</html>",
        html_escape(&diagram.source)
    );

    fs::write(&path, html)?;
    Ok(path)
}

fn open_in_browser(path: &Path) -> Result<bool> {
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "", &path.display().to_string()])
            .spawn()?;
        return Ok(true);
    }

    #[cfg(target_os = "linux")]
    {
        if env::var_os("DISPLAY").is_none() && env::var_os("WAYLAND_DISPLAY").is_none() {
            return Ok(false);
        }
        // Its messages would land on top of the screen.
        Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        return Ok(true);
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(path).spawn()?;
        return Ok(true);
    }

    #[allow(unreachable_code)]
    Ok(false)
}

pub(crate) fn open_url_in_browser(url: &str) -> Result<bool> {
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd").args(["/C", "start", "", url]).spawn()?;
        return Ok(true);
    }

    #[cfg(target_os = "linux")]
    {
        if env::var_os("DISPLAY").is_none() && env::var_os("WAYLAND_DISPLAY").is_none() {
            return Ok(false);
        }
        Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        return Ok(true);
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn()?;
        return Ok(true);
    }

    #[allow(unreachable_code)]
    Ok(false)
}

fn response_summary(response: &HttpResponse) -> String {
    match (&response.error, response.status) {
        (Some(error), _) => format!("Request fallido: {error}"),
        (None, Some(status)) => format!(
            "{status} {} · {} · {}",
            response.reason,
            http::format_elapsed(response.elapsed),
            http::format_size(response.size)
        ),
        (None, None) => String::from("Request sin respuesta"),
    }
}

/// Short, human readable name of a path, for status messages.
fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

/// Moves `target` into the trash under a unique, timestamped name and returns
/// where it landed. Used by delete and by undoing a copy, so no user action in
/// mdnav ever removes bytes outright.
fn move_to_trash(target: &Path) -> Result<PathBuf> {
    let trash = trash_dir()?;
    fs::create_dir_all(&trash).with_context(|| format!("No se pudo crear {}", trash.display()))?;

    let name = display_name(target);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);

    let mut dest = trash.join(format!("{stamp}-{name}"));
    let mut attempt = 1u32;
    while dest.exists() {
        dest = trash.join(format!("{stamp}-{attempt}-{name}"));
        attempt += 1;
    }

    move_path(target, &dest)?;
    Ok(dest)
}

/// Removes trash entries older than `TRASH_MAX_AGE`. Best effort: a failure
/// here must never keep mdnav from starting.
fn prune_trash() {
    let Ok(trash) = trash_dir() else {
        return;
    };
    let Ok(entries) = fs::read_dir(&trash) else {
        return;
    };
    let now = SystemTime::now();

    for entry in entries.flatten() {
        let expired = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .map(|age| age > TRASH_MAX_AGE)
            .unwrap_or(false);

        if !expired {
            continue;
        }

        let path = entry.path();
        let _ = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
    }
}

fn git_is_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn parse_git_status_line(line: &str) -> Option<(&str, GitStatusKind)> {
    if line.len() < 4 {
        return None;
    }

    let status = &line[..2];
    let raw_path = line[3..]
        .split_once(" -> ")
        .map(|(_, new_path)| new_path)
        .unwrap_or(&line[3..])
        .trim_end_matches('/');

    if raw_path.is_empty() {
        return None;
    }

    let kind = if status == "!!" {
        GitStatusKind::Ignored
    } else if status == "??" {
        GitStatusKind::Untracked
    } else if status.contains('U') || matches!(status, "AA" | "DD") {
        GitStatusKind::Conflicted
    } else if status.contains('D') {
        GitStatusKind::Deleted
    } else if status.contains('R') {
        GitStatusKind::Renamed
    } else if status.as_bytes().first().copied() != Some(b' ') {
        GitStatusKind::Staged
    } else if status.as_bytes().get(1).copied() != Some(b' ') {
        GitStatusKind::Modified
    } else {
        return None;
    };

    Some((raw_path, kind))
}

fn inject_bookmarks(items: &mut Vec<DocItem>, config: &AppConfig) {
    if !config.show_bookmarks || config.bookmarks.is_empty() {
        return;
    }
    let bookmark_items: Vec<DocItem> = config
        .bookmarks
        .iter()
        .filter_map(|bm| {
            let path = PathBuf::from(bm);
            if !path.exists() {
                return None;
            }
            let is_dir = path.is_dir();
            let name = path
                .file_name()
                .map(|n| format!("★ {}", n.to_string_lossy()))
                .unwrap_or_else(|| format!("★ {}", bm));
            Some(DocItem {
                path: path.clone(),
                name,
                relative: path,
                depth: 0,
                is_dir,
                is_bookmark: true,
            })
        })
        .collect();
    if !bookmark_items.is_empty() {
        let mut new_items = bookmark_items;
        new_items.append(items);
        *items = new_items;
    }
}

fn get_file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{}B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}M", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn is_image_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "svg" | "ico" | "webp" | "bmp" | "tiff" | "tif"
    )
}

fn count_lines_cached(
    path: &Path,
    cache: &mut HashMap<PathBuf, (SystemTime, usize)>,
) -> Option<usize> {
    let mtime = fs::metadata(path).ok()?.modified().ok()?;
    if let Some(&(cached_mtime, count)) = cache.get(path) {
        if cached_mtime == mtime {
            return Some(count);
        }
    }
    let content = fs::read_to_string(path).ok()?;
    let count = content.lines().count();
    cache.insert(path.to_path_buf(), (mtime, count));
    Some(count)
}

fn compute_tree_sig(root: &PathBuf, expanded_dirs: &BTreeSet<PathBuf>) -> u64 {
    std::iter::once(root)
        .chain(expanded_dirs.iter())
        .filter_map(|dir| fs::metadata(dir).ok()?.modified().ok())
        .filter_map(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
        .fold(0u64, |acc, d| {
            acc.wrapping_add(d.as_secs())
                .wrapping_add(d.subsec_nanos() as u64)
        })
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_porcelain_statuses() {
        let cases = [
            (
                " M docs/changed.md",
                "docs/changed.md",
                GitStatusKind::Modified,
            ),
            ("A  docs/new.md", "docs/new.md", GitStatusKind::Staged),
            (
                "?? docs/untracked.md",
                "docs/untracked.md",
                GitStatusKind::Untracked,
            ),
            ("!! target/", "target", GitStatusKind::Ignored),
            (
                " D docs/deleted.md",
                "docs/deleted.md",
                GitStatusKind::Deleted,
            ),
            (
                "R  docs/old.md -> docs/new.md",
                "docs/new.md",
                GitStatusKind::Renamed,
            ),
            (
                "UU docs/conflict.md",
                "docs/conflict.md",
                GitStatusKind::Conflicted,
            ),
        ];

        for (line, expected_path, expected_kind) in cases {
            assert_eq!(
                parse_git_status_line(line),
                Some((expected_path, expected_kind)),
                "line: {line}"
            );
        }
    }

    #[test]
    fn rejects_invalid_git_porcelain_lines() {
        assert_eq!(parse_git_status_line(""), None);
        assert_eq!(parse_git_status_line("M"), None);
        assert_eq!(parse_git_status_line("   "), None);
    }

    #[test]
    fn escapes_html_for_generated_mermaid_files() {
        assert_eq!(
            html_escape("<tag title=\"a&b\">'text'</tag>"),
            "&lt;tag title=&quot;a&amp;b&quot;&gt;&#39;text&#39;&lt;/tag&gt;"
        );
    }
}
