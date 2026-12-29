//! `:@sql` studio: a library of saved sqlite connections and queries,
//! independent of the working directory — mirrors `studio.rs` for HTTP.
//! This file owns the on-disk library (connections, their environments and
//! queries, all plain files) and the tree/prompt UI state; `sql.rs` stays
//! the pure query execution domain.
//!
//! Each connection can hold several named environments (dev/staging/prod),
//! each a single value (today a sqlite path; a future driver's connection
//! string). A secret environment's value never touches `connection.toml`:
//! it lives in a gitignored `.env` next to it, keyed by the environment
//! name — the same convention `http.rs` uses for HTTP environments.

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    http,
    sql::{self, ColumnInfo, Engine, InFlight, QueryResult, SchemaInFlight, TableInfo},
    sql_editor::QueryEditor,
    sql_form::SqlConnForm,
    sql_grid::ResultGrid,
    studio::validate_entry_name,
};

const CONNECTION_FILE: &str = "connection.toml";
const QUERY_EXT: &str = "sql";
const DEFAULT_ENVIRONMENT: &str = "default";

#[derive(Clone, Serialize, Deserialize, Default)]
struct EnvironmentFile {
    name: String,
    #[serde(default)]
    secret: bool,
    #[serde(default)]
    read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct ConnectionFile {
    engine: String,
    /// Legacy phase-2 format: a single flat path. Migrated into a `default`
    /// environment the first time the connection is written back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default)]
    environments: Vec<EnvironmentFile>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SqlEnvironmentEntry {
    pub name: String,
    pub secret: bool,
    /// Queries run here cannot change anything: the engine rejects them.
    pub read_only: bool,
    pub value: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SqlQueryEntry {
    pub name: String,
    pub path: PathBuf,
}

/// A table and its columns, cached in memory once loaded. Never written to
/// `connection.toml`: this is live database state, not configuration, and
/// would just go stale sitting on disk.
#[derive(Clone, Debug, PartialEq)]
pub struct SqlSchemaTable {
    /// Empty when the engine has no schemas (sqlite, mysql).
    pub schema: String,
    pub name: String,
    pub columns: Vec<ColumnInfo>,
    pub expanded: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SqlConnection {
    pub name: String,
    pub path: PathBuf,
    pub engine: Engine,
    pub environments: Vec<SqlEnvironmentEntry>,
    pub queries: Vec<SqlQueryEntry>,
    pub expanded: bool,
    /// Whether the "Tablas" branch is expanded. Loading is lazy and keyed
    /// off this: expanding it the first time triggers `spawn_schema`.
    pub tables_expanded: bool,
    /// Ordered by schema, so each schema is one contiguous run.
    pub tables: Option<Vec<SqlSchemaTable>>,
    pub expanded_schemas: BTreeSet<String>,
    pub tables_error: Option<String>,
}

impl SqlConnection {
    /// The name of the tables branch: postgres lists schemas right under it.
    pub fn tables_title(&self) -> &'static str {
        match self.engine {
            Engine::Postgres => "Schemas",
            Engine::Sqlite | Engine::Mysql => "Tablas",
        }
    }

    /// How many rows hang directly from the tables branch, once loaded.
    pub fn tables_count(&self) -> Option<usize> {
        let tables = self.tables.as_ref()?;
        Some(match self.engine {
            Engine::Postgres => tables.chunk_by(|a, b| a.schema == b.schema).count(),
            Engine::Sqlite | Engine::Mysql => tables.len(),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqlRow {
    Connection(usize),
    Environment(usize, usize),
    Query(usize, usize),
    /// The "Tablas" branch header under a connection.
    TablesGroup(usize),
    /// A schema under "Tablas", identified by the index of its first table.
    Schema(usize, usize),
    Table(usize, usize),
    Column(usize, usize, usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqlFocus {
    Tree,
    Query,
    Results,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SqlPromptKind {
    RenameConnection {
        path: PathBuf,
    },
    RenameQuery {
        path: PathBuf,
    },
    NewQueryName {
        connection_dir: PathBuf,
        /// Saving was the way to close the tab: do it once it has a name.
        close_tab: bool,
    },
    RenameEnvironment {
        connection_dir: PathBuf,
        old_name: String,
    },
    ConfirmDeleteConnection {
        path: PathBuf,
        label: String,
    },
    ConfirmDeleteQuery {
        path: PathBuf,
        label: String,
    },
    ConfirmDeleteEnvironment {
        connection_dir: PathBuf,
        name: String,
        label: String,
    },
}

pub struct SqlPrompt {
    pub kind: SqlPromptKind,
    pub title: String,
    pub input: String,
}

/// One query open in the studio, with everything that belongs to it: where
/// it runs, the query on the wire and its last result.
#[derive(Default)]
pub struct SqlTab {
    pub active_connection: Option<PathBuf>,
    pub loaded_query: Option<PathBuf>,
    /// The query text as last loaded, saved or run. Compared against
    /// `query_input` to decide whether closing would lose work.
    pub loaded_query_snapshot: String,
    pub query_input: QueryEditor,
    pub in_flight: Option<InFlight>,
    pub result: Option<QueryResult>,
    /// The engine, query text and connection value the current/last page
    /// came from — fetching another page re-runs exactly this, regardless
    /// of what the user has since typed into `query_input`.
    pub last_run_engine: Engine,
    pub last_run_query: String,
    pub last_run_db_path: String,
    pub last_run_read_only: bool,
    pub grid: ResultGrid,
}

impl SqlTab {
    /// True when the query editor holds text that neither matches the
    /// loaded/saved file nor has just been run: closing would lose it.
    pub fn is_dirty(&self) -> bool {
        let text = self.query_input.text();
        !text.trim().is_empty() && text != self.loaded_query_snapshot
    }

    /// Nothing in it worth keeping: opening a query can take its place.
    fn is_blank(&self) -> bool {
        self.loaded_query.is_none()
            && self.in_flight.is_none()
            && self.query_input.text().trim().is_empty()
    }

    /// The name of its file, or else how its text starts.
    pub fn label(&self) -> String {
        let name = self.loaded_query.as_ref().and_then(|path| path.file_stem());
        if let Some(name) = name {
            return name.to_string_lossy().into_owned();
        }
        let mut lines = self.query_input.text().lines().map(str::trim);
        match lines.find(|line| !line.is_empty()) {
            Some(line) => line.replace('\t', " "),
            None => String::from("nueva"),
        }
    }
}

/// What the save-or-discard prompt is holding back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqlExitPrompt {
    CloseTab,
    /// Leaving mdnav, which is when the tabs are lost.
    Quit,
}

pub struct SqlStudio {
    pub active: bool,
    pub focus: SqlFocus,
    pub connections_root: Option<PathBuf>,
    pub connections: Vec<SqlConnection>,
    pub cursor: usize,
    /// Never empty. They outlive closing the studio, until mdnav exits.
    pub tabs: Vec<SqlTab>,
    pub current: usize,
    /// Width of the tree, 1 to 5 (Shift+1..5).
    pub split_level: u8,
    /// While the query has the focus it takes the results' space too (F4).
    pub query_expanded: bool,
    /// While the result has the focus it takes the whole screen (Shift+0).
    pub result_expanded: bool,
    pub prompt: Option<SqlPrompt>,
    /// The connection form (new connection, new environment or edit), when
    /// open. Takes every key until it is saved or cancelled.
    pub form: Option<SqlConnForm>,
    pub exit_prompt: Option<SqlExitPrompt>,
    /// Which connection (by index) is loading its table list, if any.
    pub schema_in_flight: Option<(usize, SchemaInFlight)>,
}

impl Default for SqlStudio {
    fn default() -> Self {
        Self {
            active: false,
            focus: SqlFocus::Tree,
            connections_root: None,
            connections: Vec::new(),
            cursor: 0,
            tabs: vec![SqlTab::default()],
            current: 0,
            split_level: 2,
            query_expanded: false,
            result_expanded: false,
            prompt: None,
            form: None,
            exit_prompt: None,
            schema_in_flight: None,
        }
    }
}

impl SqlStudio {
    /// Hides the studio. The tabs stay as they are, running queries
    /// included; the table lists are dropped so reopening reloads them.
    pub fn close(&mut self) {
        self.active = false;
        self.schema_in_flight = None;
        self.prompt = None;
        self.form = None;
        self.exit_prompt = None;
        self.tab_mut().query_input.close_suggestions();
        let row = self.selected_row().map(|row| match row {
            SqlRow::Schema(ci, _) | SqlRow::Table(ci, _) | SqlRow::Column(ci, ..) => {
                SqlRow::TablesGroup(ci)
            }
            row => row,
        });
        for connection in &mut self.connections {
            connection.tables = None;
            connection.tables_error = None;
            connection.tables_expanded = false;
        }
        self.cursor = row.and_then(|row| self.row_index(row)).unwrap_or(0);
    }

    pub fn tab(&self) -> &SqlTab {
        &self.tabs[self.current]
    }

    pub fn tab_mut(&mut self) -> &mut SqlTab {
        &mut self.tabs[self.current]
    }

    /// Opens an empty tab next to the current one, on the same connection.
    pub fn new_tab(&mut self) {
        let tab = SqlTab {
            active_connection: self.tab().active_connection.clone(),
            ..SqlTab::default()
        };
        self.tab_mut().query_input.close_suggestions();
        self.current += 1;
        self.tabs.insert(self.current, tab);
    }

    /// Goes to the next or previous tab, around the ends.
    pub fn cycle_tab(&mut self, forward: bool) {
        self.tab_mut().query_input.close_suggestions();
        let count = self.tabs.len();
        let step = if forward { 1 } else { count - 1 };
        self.current = (self.current + step) % count;
    }

    /// Closes a tab, abandoning its query if one is on the wire: the worker
    /// thread finishes on its own and its result is discarded.
    pub fn close_tab(&mut self, index: usize) {
        let removed = self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.tabs.push(SqlTab {
                active_connection: removed.active_connection,
                ..SqlTab::default()
            });
        }
        if index < self.current || self.current == self.tabs.len() {
            self.current -= 1;
        }
    }

    pub fn tab_of(&self, query: &Path) -> Option<usize> {
        let mut tabs = self.tabs.iter();
        tabs.position(|tab| tab.loaded_query.as_deref() == Some(query))
    }

    /// Puts a saved query in the current tab if it is blank, or else in a
    /// new one.
    pub fn load_in_tab(&mut self, path: PathBuf, contents: String) {
        if !self.tab().is_blank() {
            self.new_tab();
        }
        let mut tab = SqlTab {
            loaded_query: Some(path),
            loaded_query_snapshot: contents.clone(),
            ..SqlTab::default()
        };
        tab.query_input.set(contents);
        *self.tab_mut() = tab;
    }

    /// Rereads the files of the tabs without unsaved changes: they may have
    /// been edited outside while the studio was closed, and running the old
    /// text would write it back.
    pub fn reload_unchanged_tabs(&mut self) {
        for tab in &mut self.tabs {
            let Some(path) = tab.loaded_query.as_ref() else {
                continue;
            };
            if tab.query_input.text() != tab.loaded_query_snapshot {
                continue;
            }
            match read_query(path) {
                Ok(contents) if contents != tab.loaded_query_snapshot => {
                    tab.loaded_query_snapshot = contents.clone();
                    tab.query_input.set(contents);
                }
                _ => {}
            }
        }
    }

    /// Points every tab at a connection folder's new place.
    pub fn connection_moved(&mut self, from: &Path, to: &Path) {
        for tab in &mut self.tabs {
            for path in [&mut tab.active_connection, &mut tab.loaded_query] {
                let rest = path.as_ref().and_then(|p| p.strip_prefix(from).ok());
                if let Some(rest) = rest.map(Path::to_path_buf) {
                    // Joining an empty path would add a trailing slash.
                    *path = Some(if rest.as_os_str().is_empty() {
                        to.to_path_buf()
                    } else {
                        to.join(rest)
                    });
                }
            }
        }
    }

    /// Detaches every tab from a deleted connection. Their text stays.
    pub fn connection_deleted(&mut self, dir: &Path) {
        for tab in &mut self.tabs {
            for path in [&mut tab.active_connection, &mut tab.loaded_query] {
                if path.as_ref().is_some_and(|p| p.starts_with(dir)) {
                    *path = None;
                }
            }
        }
    }

    /// The connection the current tab runs against.
    pub fn active_index(&self) -> Option<usize> {
        let active = self.tab().active_connection.as_ref()?;
        self.connections.iter().position(|c| &c.path == active)
    }

    /// Refreshes what the query field suggests from the tables loaded for
    /// the active connection.
    pub fn suggest(&mut self, forced: bool) {
        let index = self.active_index();
        let input = &mut self.tabs[self.current].query_input;
        let connection = index.map(|index| &self.connections[index]);
        match connection.and_then(|c| Some((c.engine, c.tables.as_ref()?))) {
            Some((engine, tables)) => input.suggest(engine, tables, forced),
            None => input.close_suggestions(),
        }
    }

    pub fn cycle_focus(&mut self) {
        self.focus = match self.focus {
            SqlFocus::Tree => SqlFocus::Query,
            SqlFocus::Query => SqlFocus::Results,
            SqlFocus::Results => SqlFocus::Tree,
        };
    }

    pub fn cycle_focus_back(&mut self) {
        self.focus = match self.focus {
            SqlFocus::Tree => SqlFocus::Results,
            SqlFocus::Query => SqlFocus::Tree,
            SqlFocus::Results => SqlFocus::Query,
        };
    }

    pub fn visible_rows(&self) -> Vec<SqlRow> {
        let mut rows = Vec::new();
        for (ci, connection) in self.connections.iter().enumerate() {
            rows.push(SqlRow::Connection(ci));
            if connection.expanded {
                for ei in 0..connection.environments.len() {
                    rows.push(SqlRow::Environment(ci, ei));
                }
                rows.push(SqlRow::TablesGroup(ci));
                if connection.tables_expanded {
                    if let Some(tables) = &connection.tables {
                        for (ti, table) in tables.iter().enumerate() {
                            if !table.schema.is_empty() {
                                if ti == 0 || tables[ti - 1].schema != table.schema {
                                    rows.push(SqlRow::Schema(ci, ti));
                                }
                                if !connection.expanded_schemas.contains(&table.schema) {
                                    continue;
                                }
                            }
                            rows.push(SqlRow::Table(ci, ti));
                            if table.expanded {
                                for coli in 0..table.columns.len() {
                                    rows.push(SqlRow::Column(ci, ti, coli));
                                }
                            }
                        }
                    }
                }
                for qi in 0..connection.queries.len() {
                    rows.push(SqlRow::Query(ci, qi));
                }
            }
        }
        rows
    }

    pub fn selected_row(&self) -> Option<SqlRow> {
        self.visible_rows().get(self.cursor).copied()
    }

    /// The connection folder that owns whatever row is currently focused —
    /// `n`/`Shift+E` use this so they work from a connection, environment or
    /// query row alike.
    pub fn selected_connection_dir(&self) -> Option<PathBuf> {
        match self.selected_row()? {
            SqlRow::Connection(ci)
            | SqlRow::Environment(ci, _)
            | SqlRow::Query(ci, _)
            | SqlRow::TablesGroup(ci)
            | SqlRow::Schema(ci, _)
            | SqlRow::Table(ci, _)
            | SqlRow::Column(ci, _, _) => Some(self.connections[ci].path.clone()),
        }
    }

    pub fn move_cursor(&mut self, delta: i32) {
        let len = self.visible_rows().len();
        if len == 0 {
            self.cursor = 0;
            return;
        }
        self.cursor = (self.cursor as i32 + delta).clamp(0, len as i32 - 1) as usize;
    }

    pub fn clamp_cursor(&mut self) {
        let len = self.visible_rows().len();
        if self.cursor >= len {
            self.cursor = len.saturating_sub(1);
        }
    }

    /// Stores a freshly loaded table list. A lone schema starts expanded:
    /// there is nothing to choose from.
    pub fn set_tables(&mut self, index: usize, tables: Vec<TableInfo>) {
        let Some(connection) = self.connections.get_mut(index) else {
            return;
        };
        let schemas: BTreeSet<String> = tables.iter().map(|t| t.schema.clone()).collect();
        if schemas.len() == 1 {
            connection.expanded_schemas = schemas;
        }
        connection.tables = Some(
            tables
                .into_iter()
                .map(|table| SqlSchemaTable {
                    schema: table.schema,
                    name: table.name,
                    columns: table.columns,
                    expanded: false,
                })
                .collect(),
        );
        connection.tables_error = None;
    }

    /// Expands/collapses the schema whose first table is `table`.
    pub fn toggle_schema(&mut self, index: usize, table: usize) {
        let Some(connection) = self.connections.get_mut(index) else {
            return;
        };
        let Some(schema) = connection
            .tables
            .as_ref()
            .and_then(|tables| tables.get(table))
            .map(|table| table.schema.clone())
        else {
            return;
        };
        if !connection.expanded_schemas.remove(&schema) {
            connection.expanded_schemas.insert(schema);
        }
    }

    pub fn toggle_expanded(&mut self, index: usize) {
        if let Some(connection) = self.connections.get_mut(index) {
            connection.expanded = !connection.expanded;
        }
    }

    /// Selects the connection at `path` in the tree: expands it, makes it
    /// the active connection and moves the cursor onto its row.
    pub fn focus_connection(&mut self, path: &Path) {
        let Some(index) = self.connections.iter().position(|c| c.path == path) else {
            return;
        };
        self.connections[index].expanded = true;
        self.tab_mut().active_connection = Some(path.to_path_buf());
        if let Some(cursor) = self.row_index(SqlRow::Connection(index)) {
            self.cursor = cursor;
        }
    }

    /// Makes the current tab run against the connection that owns `query`.
    pub fn use_connection_of(&mut self, query: &Path) {
        let mut connections = self.connections.iter();
        let owner = connections.find(|c| c.queries.iter().any(|q| q.path == query));
        if let Some(path) = owner.map(|connection| connection.path.clone()) {
            self.tab_mut().active_connection = Some(path);
        }
    }

    /// Selects the query at `path` in the tree: expands its parent
    /// connection and moves the cursor onto the query's row. The current tab
    /// may be on another connection, and stays there.
    pub fn focus_query(&mut self, path: &Path) {
        let Some((ci, qi)) = self
            .connections
            .iter()
            .enumerate()
            .find_map(|(ci, connection)| {
                connection
                    .queries
                    .iter()
                    .position(|query| query.path == path)
                    .map(|qi| (ci, qi))
            })
        else {
            return;
        };
        self.connections[ci].expanded = true;
        if let Some(cursor) = self.row_index(SqlRow::Query(ci, qi)) {
            self.cursor = cursor;
        }
    }

    /// Drops a connection's cached table list, so the next expand of
    /// "Tablas" loads it again — used after its value was edited.
    pub fn forget_schema(&mut self, path: &Path) {
        if let Some(connection) = self.connections.iter_mut().find(|c| c.path == path) {
            connection.tables = None;
            connection.tables_error = None;
            connection.tables_expanded = false;
        }
    }

    fn row_index(&self, target: SqlRow) -> Option<usize> {
        self.visible_rows().iter().position(|row| *row == target)
    }
}

// ── Persistence: the library lives independent of the working directory ────

/// The folder that holds every saved connection, independent of the working
/// directory. Mirrors `studio::collections_dir`.
pub fn connections_dir(custom: &str) -> Result<PathBuf> {
    let path = if custom.trim().is_empty() {
        dirs::config_dir()
            .context("No se pudo resolver la carpeta de config")?
            .join("mdnav")
            .join("sql")
    } else {
        PathBuf::from(custom.trim())
    };
    fs::create_dir_all(&path).with_context(|| format!("No se pudo crear {}", path.display()))?;
    Ok(http::canonical_path(&path))
}

/// Loads the library, seeding a starter connection with an example table
/// the first time it is opened — same idea as the HTTP studio's example
/// collection.
pub fn ensure_library(dir: &Path) -> Result<Vec<SqlConnection>> {
    fs::create_dir_all(dir)?;
    let mut found = list_connections(dir);
    if found.is_empty() {
        create_example_connection(dir)?;
        found = list_connections(dir);
    }
    if let Some(first) = found.first_mut() {
        first.expanded = true;
    }
    Ok(found)
}

fn create_example_connection(dir: &Path) -> Result<()> {
    let folder = dir.join("ejemplo");
    fs::create_dir_all(&folder)?;
    let db_path = folder.join("ejemplo.sqlite");
    sql::init_example_db(&db_path)?;
    write_connection_file(
        &folder,
        "sqlite",
        vec![EnvironmentFile {
            name: DEFAULT_ENVIRONMENT.to_string(),
            secret: false,
            read_only: false,
            value: Some(db_path.to_string_lossy().into_owned()),
        }],
    )?;
    write_query(
        &folder.join(format!("listar-notas.{QUERY_EXT}")),
        "SELECT * FROM notas ORDER BY id;",
    )?;
    Ok(())
}

/// Re-scans the library from disk, carrying over which connections were
/// expanded so a refresh after a CRUD op does not collapse the tree.
pub fn refresh(dir: &Path, previous: &[SqlConnection]) -> Vec<SqlConnection> {
    let mut connections = list_connections(dir);
    for connection in connections.iter_mut() {
        if let Some(prior) = previous.iter().find(|p| p.path == connection.path) {
            connection.expanded = prior.expanded;
            connection.tables_expanded = prior.tables_expanded;
            connection.tables = prior.tables.clone();
            connection.expanded_schemas = prior.expanded_schemas.clone();
            connection.tables_error = prior.tables_error.clone();
        }
    }
    connections
}

fn list_connections(dir: &Path) -> Vec<SqlConnection> {
    let mut connections = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return connections;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if let Some(connection) = load_connection(&path) {
            connections.push(connection);
        }
    }
    connections.sort_by_key(|connection| connection.name.to_lowercase());
    connections
}

fn load_connection(dir: &Path) -> Option<SqlConnection> {
    let file = load_connection_file(dir)?;
    let name = dir.file_name()?.to_string_lossy().into_owned();
    Some(SqlConnection {
        name,
        path: http::canonical_path(dir),
        engine: Engine::from_stored(&file.engine),
        environments: resolve_environments(dir, &file),
        queries: list_queries(dir),
        expanded: false,
        tables_expanded: false,
        expanded_schemas: BTreeSet::new(),
        tables: None,
        tables_error: None,
    })
}

fn load_connection_file(dir: &Path) -> Option<ConnectionFile> {
    let text = fs::read_to_string(dir.join(CONNECTION_FILE)).ok()?;
    toml::from_str(&text).ok()
}

/// Turns the stored entries (secret values kept out of `connection.toml`)
/// into ready-to-use environments, falling back to the legacy phase-2 flat
/// `path` field when nothing has been migrated to `environments` yet.
fn resolve_environments(dir: &Path, file: &ConnectionFile) -> Vec<SqlEnvironmentEntry> {
    if !file.environments.is_empty() {
        let dotenv = http::read_dotenv(dir);
        return file
            .environments
            .iter()
            .map(|entry| {
                let value = if entry.secret {
                    dotenv
                        .get(&secret_key(&entry.name))
                        .cloned()
                        .unwrap_or_default()
                } else {
                    entry.value.clone().unwrap_or_default()
                };
                SqlEnvironmentEntry {
                    name: entry.name.clone(),
                    secret: entry.secret,
                    read_only: entry.read_only,
                    value,
                }
            })
            .collect();
    }
    match &file.path {
        Some(path) => vec![SqlEnvironmentEntry {
            name: DEFAULT_ENVIRONMENT.to_string(),
            secret: false,
            read_only: false,
            value: path.clone(),
        }],
        None => Vec::new(),
    }
}

/// Writes a secret to the connection's `.env` and keeps that file readable
/// only by its owner: it holds connection strings with their passwords.
fn upsert_secret(dir: &Path, key: &str, value: &str) -> Result<()> {
    http::upsert_dotenv(dir, key, value)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir.join(".env"), fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// The `.env` key a secret environment's value is stored under.
fn secret_key(env_name: &str) -> String {
    env_name
        .to_uppercase()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "_")
}

fn list_queries(dir: &Path) -> Vec<SqlQueryEntry> {
    let mut queries = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return queries;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some(QUERY_EXT) {
            continue;
        }
        let Some(name) = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
        else {
            continue;
        };
        queries.push(SqlQueryEntry { name, path });
    }
    queries.sort_by_key(|query| query.name.to_lowercase());
    queries
}

fn write_connection_file(
    dir: &Path,
    engine: &str,
    environments: Vec<EnvironmentFile>,
) -> Result<()> {
    let file = ConnectionFile {
        engine: engine.to_string(),
        path: None,
        environments,
    };
    save_connection_file(dir, &file)
}

fn save_connection_file(dir: &Path, file: &ConnectionFile) -> Result<()> {
    let text = toml::to_string(file).context("No se pudo serializar la conexion")?;
    let target = dir.join(CONNECTION_FILE);
    fs::write(&target, text).with_context(|| format!("No se pudo escribir {}", target.display()))
}

/// Drops the legacy flat `path` field once a connection gains a real
/// `environments` list, converting it into a `default` entry first if the
/// list was still empty.
fn migrate_legacy_path(file: &mut ConnectionFile) {
    if file.environments.is_empty() {
        if let Some(path) = file.path.take() {
            file.environments.push(EnvironmentFile {
                name: DEFAULT_ENVIRONMENT.to_string(),
                secret: false,
                read_only: false,
                value: Some(path),
            });
        }
    } else {
        file.path = None;
    }
}

/// Creates the connection folder with a single `default` environment. A
/// secret value goes to the folder's `.env`, never to `connection.toml`.
pub fn create_connection(
    root: &Path,
    name: &str,
    engine: Engine,
    value: &str,
    secret: bool,
    read_only: bool,
) -> Result<PathBuf> {
    validate_entry_name(name)?;
    let value = value.trim();
    if value.is_empty() {
        bail!("Hace falta el valor de conexion");
    }
    let folder = root.join(http::sanitize_file_name(name));
    if folder.exists() {
        bail!("Ya existe {}", folder.display());
    }
    fs::create_dir_all(&folder)?;
    if secret {
        upsert_secret(&folder, &secret_key(DEFAULT_ENVIRONMENT), value)?;
    }
    write_connection_file(
        &folder,
        engine.as_str(),
        vec![EnvironmentFile {
            name: DEFAULT_ENVIRONMENT.to_string(),
            secret,
            read_only,
            value: (!secret).then(|| value.to_string()),
        }],
    )?;
    Ok(http::canonical_path(&folder))
}

pub fn rename_connection(path: &Path, new_name: &str) -> Result<PathBuf> {
    validate_entry_name(new_name)?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("La conexion no tiene carpeta"))?;
    let dest = parent.join(http::sanitize_file_name(new_name));
    if dest != path && dest.exists() {
        bail!("Ya existe {}", dest.display());
    }
    if dest != path {
        fs::rename(path, &dest)
            .with_context(|| format!("No se pudo renombrar {}", path.display()))?;
    }
    Ok(http::canonical_path(&dest))
}

/// Copies the whole folder, `.env` secrets included: a duplicated
/// connection is expected to work exactly like the original.
pub fn duplicate_connection(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("La conexion no tiene carpeta"))?;
    let base = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("conexion");
    let dest = unique_sibling_dir(parent, base);
    crate::docs::copy_path(path, &dest)?;
    Ok(http::canonical_path(&dest))
}

pub fn delete_connection(path: &Path) -> Result<()> {
    fs::remove_dir_all(path).with_context(|| format!("No se pudo borrar {}", path.display()))
}

fn unique_sibling_dir(parent: &Path, base: &str) -> PathBuf {
    let mut used = HashSet::new();
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                used.insert(name.to_lowercase());
            }
        }
    }
    let mut candidate = format!("{base}-copia");
    let mut counter = 2;
    while used.contains(&candidate.to_lowercase()) {
        candidate = format!("{base}-copia-{counter}");
        counter += 1;
    }
    parent.join(candidate)
}

// ── Environments ─────────────────────────────────────────────────────────

pub fn create_environment(
    connection_dir: &Path,
    name: &str,
    value: &str,
    secret: bool,
    read_only: bool,
) -> Result<()> {
    validate_entry_name(name)?;
    let value = value.trim();
    if value.is_empty() {
        bail!("Hace falta un valor");
    }
    let mut file = load_connection_file(connection_dir)
        .ok_or_else(|| anyhow!("No se pudo leer la conexion"))?;
    migrate_legacy_path(&mut file);
    if file.environments.iter().any(|entry| entry.name == name) {
        bail!("Ya existe un entorno \"{name}\"");
    }
    if secret {
        upsert_secret(connection_dir, &secret_key(name), value)?;
        file.environments.push(EnvironmentFile {
            name: name.to_string(),
            secret: true,
            read_only,
            value: None,
        });
    } else {
        file.environments.push(EnvironmentFile {
            name: name.to_string(),
            secret: false,
            read_only,
            value: Some(value.to_string()),
        });
    }
    save_connection_file(connection_dir, &file)
}

/// Replaces an environment's value, moving it between `connection.toml`
/// and `.env` when `secret` changes so it never lingers in the old place.
pub fn update_environment(
    connection_dir: &Path,
    name: &str,
    value: &str,
    secret: bool,
    read_only: bool,
) -> Result<()> {
    let value = value.trim();
    if value.is_empty() {
        bail!("Hace falta un valor");
    }
    let mut file = load_connection_file(connection_dir)
        .ok_or_else(|| anyhow!("No se pudo leer la conexion"))?;
    migrate_legacy_path(&mut file);
    let Some(entry) = file
        .environments
        .iter_mut()
        .find(|entry| entry.name == name)
    else {
        bail!("El entorno \"{name}\" ya no existe");
    };
    if secret {
        upsert_secret(connection_dir, &secret_key(name), value)?;
        entry.value = None;
    } else {
        if entry.secret {
            http::remove_dotenv_key(connection_dir, &secret_key(name))?;
        }
        entry.value = Some(value.to_string());
    }
    entry.secret = secret;
    entry.read_only = read_only;
    save_connection_file(connection_dir, &file)
}

pub fn rename_environment(connection_dir: &Path, old_name: &str, new_name: &str) -> Result<()> {
    validate_entry_name(new_name)?;
    let mut file = load_connection_file(connection_dir)
        .ok_or_else(|| anyhow!("No se pudo leer la conexion"))?;
    migrate_legacy_path(&mut file);
    if old_name != new_name && file.environments.iter().any(|entry| entry.name == new_name) {
        bail!("Ya existe un entorno \"{new_name}\"");
    }
    let secret = {
        let Some(entry) = file
            .environments
            .iter_mut()
            .find(|entry| entry.name == old_name)
        else {
            bail!("El entorno \"{old_name}\" ya no existe");
        };
        entry.name = new_name.to_string();
        entry.secret
    };
    if secret {
        let dotenv = http::read_dotenv(connection_dir);
        if let Some(value) = dotenv.get(&secret_key(old_name)) {
            upsert_secret(connection_dir, &secret_key(new_name), value)?;
        }
        http::remove_dotenv_key(connection_dir, &secret_key(old_name))?;
    }
    save_connection_file(connection_dir, &file)
}

pub fn duplicate_environment(connection_dir: &Path, name: &str) -> Result<String> {
    let mut file = load_connection_file(connection_dir)
        .ok_or_else(|| anyhow!("No se pudo leer la conexion"))?;
    migrate_legacy_path(&mut file);
    let Some(source) = file
        .environments
        .iter()
        .find(|entry| entry.name == name)
        .cloned()
    else {
        bail!("El entorno \"{name}\" ya no existe");
    };
    let existing: HashSet<String> = file
        .environments
        .iter()
        .map(|entry| entry.name.to_lowercase())
        .collect();
    let mut candidate = format!("{name}-copia");
    let mut counter = 2;
    while existing.contains(&candidate.to_lowercase()) {
        candidate = format!("{name}-copia-{counter}");
        counter += 1;
    }
    if source.secret {
        let dotenv = http::read_dotenv(connection_dir);
        if let Some(value) = dotenv.get(&secret_key(name)) {
            upsert_secret(connection_dir, &secret_key(&candidate), value)?;
        }
    }
    file.environments.push(EnvironmentFile {
        name: candidate.clone(),
        secret: source.secret,
        read_only: source.read_only,
        value: source.value,
    });
    save_connection_file(connection_dir, &file)?;
    Ok(candidate)
}

pub fn delete_environment(connection_dir: &Path, name: &str) -> Result<()> {
    let mut file = load_connection_file(connection_dir)
        .ok_or_else(|| anyhow!("No se pudo leer la conexion"))?;
    migrate_legacy_path(&mut file);
    let before = file.environments.len();
    file.environments.retain(|entry| entry.name != name);
    if file.environments.len() == before {
        bail!("El entorno \"{name}\" ya no existe");
    }
    http::remove_dotenv_key(connection_dir, &secret_key(name))?;
    save_connection_file(connection_dir, &file)
}

// ── Queries ──────────────────────────────────────────────────────────────

pub fn create_query(connection_dir: &Path, name: &str, contents: &str) -> Result<PathBuf> {
    validate_entry_name(name)?;
    let path = connection_dir.join(format!("{}.{QUERY_EXT}", http::sanitize_file_name(name)));
    if path.exists() {
        bail!("Ya existe {}", path.display());
    }
    write_query(&path, contents)?;
    Ok(path)
}

pub fn rename_query(path: &Path, new_name: &str) -> Result<PathBuf> {
    validate_entry_name(new_name)?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("La query no tiene carpeta"))?;
    let dest = parent.join(format!(
        "{}.{QUERY_EXT}",
        http::sanitize_file_name(new_name)
    ));
    if dest != path && dest.exists() {
        bail!("Ya existe {}", dest.display());
    }
    if dest != path {
        fs::rename(path, &dest)
            .with_context(|| format!("No se pudo renombrar {}", path.display()))?;
    }
    Ok(dest)
}

pub fn duplicate_query(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("La query no tiene carpeta"))?;
    let stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("query");
    let mut used = HashSet::new();
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                used.insert(name.to_lowercase());
            }
        }
    }
    let filename = http::unique_name(
        &mut used,
        &format!("{stem}-copia"),
        &format!(".{QUERY_EXT}"),
    );
    let dest = parent.join(filename);
    fs::copy(path, &dest).with_context(|| format!("No se pudo duplicar {}", path.display()))?;
    Ok(dest)
}

pub fn delete_query(path: &Path) -> Result<()> {
    fs::remove_file(path).with_context(|| format!("No se pudo borrar {}", path.display()))
}

pub fn read_query(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("No se pudo leer {}", path.display()))
}

/// Atomic write: never leaves a half-written `.sql` file behind.
pub fn write_query(path: &Path, contents: &str) -> Result<()> {
    let tmp = path.with_extension(format!("{QUERY_EXT}.saving"));
    fs::write(&tmp, contents).with_context(|| format!("No se pudo escribir {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("No se pudo guardar {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "mdnav-sql-studio-{label}-{}-{}",
            std::process::id(),
            label.len()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn env_value<'a>(connection: &'a SqlConnection, name: &str) -> &'a str {
        &connection
            .environments
            .iter()
            .find(|entry| entry.name == name)
            .unwrap()
            .value
    }

    fn table(schema: &str, name: &str) -> TableInfo {
        TableInfo {
            schema: schema.to_string(),
            name: name.to_string(),
            columns: Vec::new(),
        }
    }

    /// The rows under "Tablas" of a studio holding one connection.
    fn table_rows(studio: &SqlStudio) -> Vec<SqlRow> {
        studio
            .visible_rows()
            .into_iter()
            .filter(|row| matches!(row, SqlRow::Schema(..) | SqlRow::Table(..)))
            .collect()
    }

    #[test]
    fn tables_are_grouped_by_schema_and_each_schema_toggles_on_its_own() {
        let dir = temp_dir("schema-tree");
        let mut studio = SqlStudio {
            connections: ensure_library(&dir).unwrap(),
            ..SqlStudio::default()
        };
        studio.connections[0].tables_expanded = true;
        studio.set_tables(
            0,
            vec![table("a", "t1"), table("a", "t2"), table("b", "t1")],
        );
        assert_eq!(
            table_rows(&studio),
            [SqlRow::Schema(0, 0), SqlRow::Schema(0, 2)]
        );

        studio.toggle_schema(0, 2);
        assert_eq!(
            table_rows(&studio),
            [
                SqlRow::Schema(0, 0),
                SqlRow::Schema(0, 2),
                SqlRow::Table(0, 2)
            ]
        );

        let refreshed = refresh(&dir, &studio.connections);
        assert!(refreshed[0].expanded_schemas.contains("b"));

        studio.toggle_schema(0, 2);
        assert_eq!(table_rows(&studio).len(), 2);

        assert_eq!(studio.connections[0].tables_title(), "Tablas");
        assert_eq!(studio.connections[0].tables_count(), Some(3));
        studio.connections[0].engine = Engine::Postgres;
        assert_eq!(studio.connections[0].tables_title(), "Schemas");
        assert_eq!(studio.connections[0].tables_count(), Some(2));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_lone_schema_starts_expanded_and_no_schema_adds_no_level() {
        let dir = temp_dir("lone-schema");
        let mut studio = SqlStudio {
            connections: ensure_library(&dir).unwrap(),
            ..SqlStudio::default()
        };
        studio.connections[0].tables_expanded = true;
        studio.set_tables(0, vec![table("public", "t1")]);
        assert_eq!(
            table_rows(&studio),
            [SqlRow::Schema(0, 0), SqlRow::Table(0, 0)]
        );

        studio.set_tables(0, vec![table("", "t1")]);
        assert_eq!(table_rows(&studio), [SqlRow::Table(0, 0)]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_library_seeds_an_example_connection_with_a_query() {
        let dir = temp_dir("empty-library");

        let connections = ensure_library(&dir).unwrap();

        assert_eq!(connections.len(), 1);
        let example = &connections[0];
        assert_eq!(example.name, "ejemplo");
        assert!(example.expanded);
        assert_eq!(example.queries.len(), 1);
        assert_eq!(example.environments.len(), 1);
        let db_path = env_value(example, DEFAULT_ENVIRONMENT);
        assert!(Path::new(db_path).exists());

        let rows = sql::run_sqlite_query(db_path, "SELECT COUNT(*) FROM notas", 0);
        assert!(rows.error.is_none());
    }

    #[test]
    fn create_rename_duplicate_and_delete_a_connection() {
        let dir = temp_dir("connection-crud");
        let db_path = dir.join("datos.sqlite");
        sql::init_example_db(&db_path).unwrap();

        let created = create_connection(
            &dir,
            "local",
            Engine::Sqlite,
            &db_path.to_string_lossy(),
            false,
            false,
        )
        .unwrap();
        assert!(created.join(CONNECTION_FILE).exists());

        let renamed = rename_connection(&created, "principal").unwrap();
        assert!(renamed.ends_with("principal"));
        assert!(!created.exists());

        let duplicated = duplicate_connection(&renamed).unwrap();
        assert!(duplicated.join(CONNECTION_FILE).exists());
        assert_ne!(duplicated, renamed);

        let listed = list_connections(&dir);
        assert_eq!(listed.len(), 2);

        delete_connection(&duplicated).unwrap();
        assert!(!duplicated.exists());
        assert_eq!(list_connections(&dir).len(), 1);
    }

    #[test]
    fn create_rename_duplicate_and_delete_a_query() {
        let dir = temp_dir("query-crud");
        let db_path = dir.join("datos.sqlite");
        sql::init_example_db(&db_path).unwrap();
        let connection_dir = create_connection(
            &dir,
            "local",
            Engine::Sqlite,
            &db_path.to_string_lossy(),
            false,
            false,
        )
        .unwrap();

        let created = create_query(&connection_dir, "listar", "SELECT 1;").unwrap();
        assert_eq!(read_query(&created).unwrap(), "SELECT 1;");

        let renamed = rename_query(&created, "contar").unwrap();
        assert!(renamed.ends_with("contar.sql"));
        assert!(!created.exists());

        let duplicated = duplicate_query(&renamed).unwrap();
        assert_eq!(read_query(&duplicated).unwrap(), "SELECT 1;");

        let queries = list_queries(&connection_dir);
        assert_eq!(queries.len(), 2);

        delete_query(&duplicated).unwrap();
        assert_eq!(list_queries(&connection_dir).len(), 1);
    }

    #[test]
    fn write_query_is_atomic_and_leaves_no_temp_file_behind() {
        let dir = temp_dir("atomic-write");
        let path = dir.join("consulta.sql");

        write_query(&path, "SELECT 1;").unwrap();
        write_query(&path, "SELECT 2;").unwrap();

        assert_eq!(read_query(&path).unwrap(), "SELECT 2;");
        assert!(!path.with_extension("sql.saving").exists());
    }

    #[test]
    fn refresh_preserves_expanded_state_by_path() {
        let dir = temp_dir("refresh");
        let db_path = dir.join("datos.sqlite");
        sql::init_example_db(&db_path).unwrap();
        create_connection(
            &dir,
            "local",
            Engine::Sqlite,
            &db_path.to_string_lossy(),
            false,
            false,
        )
        .unwrap();

        let mut connections = list_connections(&dir);
        connections[0].expanded = true;

        let refreshed = refresh(&dir, &connections);

        assert!(refreshed[0].expanded);
    }

    #[test]
    fn legacy_flat_path_is_read_as_a_default_environment() {
        let dir = temp_dir("legacy-path");
        let connection_dir = dir.join("vieja");
        fs::create_dir_all(&connection_dir).unwrap();
        fs::write(
            connection_dir.join(CONNECTION_FILE),
            "engine = \"sqlite\"\npath = \"/tmp/vieja.sqlite\"\n",
        )
        .unwrap();

        let connection = load_connection(&connection_dir).unwrap();

        assert_eq!(connection.environments.len(), 1);
        assert_eq!(
            env_value(&connection, DEFAULT_ENVIRONMENT),
            "/tmp/vieja.sqlite"
        );
    }

    #[test]
    fn secret_environment_value_is_stored_in_dotenv_not_toml() {
        let dir = temp_dir("secret-env");
        let db_path = dir.join("datos.sqlite");
        sql::init_example_db(&db_path).unwrap();
        let connection_dir = create_connection(
            &dir,
            "local",
            Engine::Sqlite,
            &db_path.to_string_lossy(),
            false,
            false,
        )
        .unwrap();

        create_environment(
            &connection_dir,
            "prod",
            "postgres://user:s3cret@host/db",
            true,
            false,
        )
        .unwrap();

        let toml_text = fs::read_to_string(connection_dir.join(CONNECTION_FILE)).unwrap();
        assert!(!toml_text.contains("s3cret"));

        let connection = load_connection(&connection_dir).unwrap();
        assert_eq!(
            env_value(&connection, "prod"),
            "postgres://user:s3cret@host/db"
        );
    }

    #[test]
    fn a_secret_connection_keeps_its_value_out_of_the_toml() {
        let dir = temp_dir("secret-conn");
        let value = "postgres://ana:s3cret@host:5432/ventas";
        let connection_dir =
            create_connection(&dir, "ventas", Engine::Postgres, value, true, false).unwrap();

        let toml_text = fs::read_to_string(connection_dir.join(CONNECTION_FILE)).unwrap();
        assert!(!toml_text.contains("s3cret"));

        let connection = load_connection(&connection_dir).unwrap();
        assert_eq!(connection.engine, Engine::Postgres);
        assert!(connection.environments[0].secret);
        assert_eq!(env_value(&connection, DEFAULT_ENVIRONMENT), value);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(connection_dir.join(".env"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn update_environment_moves_the_value_between_toml_and_dotenv() {
        let dir = temp_dir("update-env");
        let connection_dir = create_connection(
            &dir,
            "ventas",
            Engine::Postgres,
            "postgres://ana:vieja@host/ventas",
            false,
            false,
        )
        .unwrap();
        let toml_path = connection_dir.join(CONNECTION_FILE);
        assert!(fs::read_to_string(&toml_path).unwrap().contains("vieja"));

        // Plain -> secret: the new value lands in .env only.
        let secret_value = "postgres://ana:nueva@host/ventas";
        update_environment(
            &connection_dir,
            DEFAULT_ENVIRONMENT,
            secret_value,
            true,
            false,
        )
        .unwrap();
        let toml_text = fs::read_to_string(&toml_path).unwrap();
        assert!(!toml_text.contains("vieja") && !toml_text.contains("nueva"));
        let connection = load_connection(&connection_dir).unwrap();
        assert!(connection.environments[0].secret);
        assert_eq!(env_value(&connection, DEFAULT_ENVIRONMENT), secret_value);

        // Secret -> plain: back in the toml, and gone from .env.
        let plain_value = "postgres://ana@host/ventas";
        update_environment(
            &connection_dir,
            DEFAULT_ENVIRONMENT,
            plain_value,
            false,
            false,
        )
        .unwrap();
        let connection = load_connection(&connection_dir).unwrap();
        assert!(!connection.environments[0].secret);
        assert_eq!(env_value(&connection, DEFAULT_ENVIRONMENT), plain_value);
        assert!(http::read_dotenv(&connection_dir).is_empty());

        assert!(
            update_environment(&connection_dir, "no-existe", plain_value, false, false).is_err()
        );
        assert!(
            update_environment(&connection_dir, DEFAULT_ENVIRONMENT, "  ", false, false).is_err()
        );
    }

    #[test]
    fn read_only_is_stored_and_survives_renames_and_copies() {
        let dir = temp_dir("read-only");
        let path =
            create_connection(&dir, "dwh", Engine::Postgres, "postgres://h/b", true, true).unwrap();
        rename_environment(&path, DEFAULT_ENVIRONMENT, "prod").unwrap();
        duplicate_environment(&path, "prod").unwrap();
        create_environment(&path, "dev", "postgres://h/dev", false, false).unwrap();
        let flags = |dir: &Path| -> Vec<bool> {
            let connection = load_connection(dir).unwrap();
            connection
                .environments
                .iter()
                .map(|e| e.read_only)
                .collect()
        };
        assert_eq!(flags(&path), [true, true, false]);
        update_environment(&path, "prod", "postgres://h/b", true, false).unwrap();
        assert_eq!(flags(&path), [false, true, false]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rename_duplicate_and_delete_an_environment() {
        let dir = temp_dir("env-crud");
        let db_path = dir.join("datos.sqlite");
        sql::init_example_db(&db_path).unwrap();
        let connection_dir = create_connection(
            &dir,
            "local",
            Engine::Sqlite,
            &db_path.to_string_lossy(),
            false,
            false,
        )
        .unwrap();
        create_environment(&connection_dir, "staging", "secreta", true, false).unwrap();

        rename_environment(&connection_dir, "staging", "qa").unwrap();
        let connection = load_connection(&connection_dir).unwrap();
        assert!(connection
            .environments
            .iter()
            .any(|entry| entry.name == "qa"));
        assert_eq!(env_value(&connection, "qa"), "secreta");

        let duplicated_name = duplicate_environment(&connection_dir, "qa").unwrap();
        let connection = load_connection(&connection_dir).unwrap();
        assert_eq!(env_value(&connection, &duplicated_name), "secreta");

        delete_environment(&connection_dir, &duplicated_name).unwrap();
        let connection = load_connection(&connection_dir).unwrap();
        assert!(!connection
            .environments
            .iter()
            .any(|entry| entry.name == duplicated_name));
    }

    fn studio_with(texts: &[&str]) -> SqlStudio {
        let mut studio = SqlStudio::default();
        for (index, text) in texts.iter().enumerate() {
            if index > 0 {
                studio.new_tab();
            }
            studio.tab_mut().query_input.set(text.to_string());
        }
        studio
    }

    #[test]
    fn closing_the_studio_keeps_the_tabs() {
        let mut studio = studio_with(&["SELECT 1", "SELECT 2"]);
        studio.active = true;
        studio.close();
        assert!(!studio.active);
        assert_eq!(studio.tabs.len(), 2);
        assert_eq!(studio.tab().query_input.text(), "SELECT 2");
        assert!(studio.tab().is_dirty());
    }

    #[test]
    fn tabs_cycle_around_and_one_is_always_left() {
        let mut studio = studio_with(&["a", "b", "c"]);
        studio.cycle_tab(true);
        assert_eq!(studio.tab().label(), "a");
        studio.cycle_tab(false);
        assert_eq!(studio.tab().label(), "c");
        studio.close_tab(0);
        assert_eq!(studio.tab().label(), "c");
        studio.close_tab(studio.current);
        assert_eq!(studio.tab().label(), "b");
        studio.close_tab(studio.current);
        assert_eq!((studio.tabs.len(), studio.current), (1, 0));
        assert_eq!(studio.tab().label(), "nueva");
    }

    #[test]
    fn a_query_opens_in_a_blank_tab_or_in_a_new_one() {
        let mut studio = SqlStudio::default();
        studio.load_in_tab(PathBuf::from("/c/uno.sql"), String::from("SELECT 1"));
        assert_eq!(studio.tabs.len(), 1);
        studio.load_in_tab(PathBuf::from("/c/dos.sql"), String::from("SELECT 2"));
        assert_eq!(studio.tabs.len(), 2);
        assert_eq!(studio.tab().label(), "dos");
        assert!(!studio.tab().is_dirty());
        assert_eq!(studio.tab_of(Path::new("/c/uno.sql")), Some(0));
    }

    #[test]
    fn tabs_follow_a_renamed_connection_and_survive_a_deleted_one() {
        let mut studio = SqlStudio::default();
        studio.load_in_tab(PathBuf::from("/c/uno.sql"), String::from("SELECT 1"));
        studio.tab_mut().active_connection = Some(PathBuf::from("/c"));
        studio.new_tab();
        studio.connection_moved(Path::new("/c"), Path::new("/d"));
        for tab in &studio.tabs {
            assert_eq!(tab.active_connection.as_deref(), Some(Path::new("/d")));
        }
        assert_eq!(studio.tab_of(Path::new("/d/uno.sql")), Some(0));
        studio.connection_deleted(Path::new("/d"));
        assert!(studio.tabs.iter().all(|t| t.active_connection.is_none()));
        assert_eq!(studio.tabs[0].query_input.text(), "SELECT 1");
    }

    #[test]
    fn reopening_rereads_only_tabs_without_unsaved_changes() {
        let dir = temp_dir("reload-tabs");
        let (one, two) = (dir.join("uno.sql"), dir.join("dos.sql"));
        let mut studio = SqlStudio::default();
        for path in [&one, &two] {
            fs::write(path, "viejo").unwrap();
            studio.load_in_tab(path.clone(), String::from("viejo"));
            fs::write(path, "nuevo").unwrap();
        }
        studio.tab_mut().query_input.set(String::from("editado"));
        studio.reload_unchanged_tabs();
        assert_eq!(studio.tabs[0].query_input.text(), "nuevo");
        assert_eq!(studio.tabs[1].query_input.text(), "editado");
        fs::remove_dir_all(&dir).unwrap();
    }
}
