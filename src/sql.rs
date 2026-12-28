//! SQL execution domain: open a connection, run one statement, format one
//! page of its result. Pure and synchronous — no UI state lives here.
//! Threading and cancellation are the only impure bits (`spawn_query`,
//! `InFlight::cancel`), mirroring `http::spawn_request`.
//!
//! Three engines are supported behind the same `QueryResult` shape: sqlite
//! (via `rusqlite`), postgres (via the sync `postgres` crate) and mysql (via
//! the sync `mysql` crate). Each engine connects fresh for every query —
//! simple to reason about from a one-shot worker thread, and cheap enough
//! for a TUI helper that is not a connection-pooled server.
//!
//! A query that returns rows is never collected whole into memory: `run_*`
//! skips to `offset`, reads at most `PAGE_SIZE` rows and peeks one more to
//! set `has_more`, so a result with millions of rows costs one page, not all
//! of them. The studio re-runs the same query at a later `offset` to fetch
//! the next page — a re-scan, not a resumed cursor, which is simpler to run
//! from a one-shot worker thread and cheap enough for a TUI helper.
//!
//! Postgres TLS is driven entirely by `sslmode` in the connection string
//! (default `prefer`, handled by tokio-postgres itself): the same TLS
//! connector is always offered, and the library decides whether to use it.
//! Mysql has no such built-in fallback, so `mysql_connect` reimplements
//! "prefer" by hand: try TLS first, and if the server reports it does not
//! speak it, retry in plain text. Both engines accept an `sslinsecure=true`
//! flag appended to the connection string to skip certificate validation
//! (for a self-signed or internal-CA server) without giving up encryption.
//! Postgres column rendering covers the common scalar types (bool,
//! int2/4/8, float4/8, numeric, text/varchar, uuid, json/jsonb, date/time/
//! timestamp[tz]); anything else renders as `<tipo no soportado>` rather
//! than guessing. Mysql renders every value through its own untyped
//! `Value`, which already covers every column type the wire protocol can
//! send, so it has no such gap.

use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result as AnyResult};
use mysql::prelude::Queryable;
use postgres::fallible_iterator::FallibleIterator;
use rusqlite::{types::ValueRef, Connection, InterruptHandle};

/// Rows fetched per page. Bounds memory and worker time regardless of how
/// many rows the query would actually return.
pub const PAGE_SIZE: usize = 200;

/// Which driver a connection's value (path or connection string) is read
/// with. Stored per connection, shared by all of its environments.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Engine {
    #[default]
    Sqlite,
    Postgres,
    Mysql,
}

impl Engine {
    /// Strict parse, for the "new connection" prompt: unrecognized text is
    /// rejected rather than silently defaulting to sqlite.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_lowercase().as_str() {
            "sqlite" | "sqlite3" => Some(Self::Sqlite),
            "postgres" | "postgresql" | "pg" => Some(Self::Postgres),
            "mysql" | "maria" | "mariadb" => Some(Self::Mysql),
            _ => None,
        }
    }

    /// Lenient parse, for reading a saved `connection.toml`: an unknown or
    /// missing value falls back to sqlite rather than failing to load.
    pub fn from_stored(text: &str) -> Self {
        Self::parse(text).unwrap_or(Self::Sqlite)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
        }
    }

    /// Shown as the prompt title when asking for a connection's (or
    /// environment's) value, so the user knows the shape expected.
    pub fn value_hint(&self) -> &'static str {
        match self {
            Self::Sqlite => "Ruta del archivo .sqlite",
            Self::Postgres => "postgres://usuario:clave@host:5432/base",
            Self::Mysql => "mysql://usuario:clave@host:3306/base",
        }
    }
}

/// Creates a fresh sqlite file with a tiny demo table, for the starter
/// connection the library seeds the first time `:@sql` runs empty.
pub fn init_example_db(path: &Path) -> AnyResult<()> {
    let conn =
        Connection::open(path).with_context(|| format!("No se pudo crear {}", path.display()))?;
    conn.execute_batch(
        "CREATE TABLE notas (id INTEGER PRIMARY KEY, titulo TEXT, contenido TEXT);
         INSERT INTO notas (titulo, contenido) VALUES
            ('Bienvenida', 'Esta es una conexion de ejemplo, podes borrarla.'),
            ('Tip', 'n crea una query nueva, c crea una conexion nueva.');",
    )
    .with_context(|| format!("No se pudo poblar {}", path.display()))?;
    Ok(())
}

/// One page of a column/row grid, ready to render in the results table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// Set instead of `rows`/`columns` for statements that return no result
    /// set (INSERT/UPDATE/DELETE/DDL).
    pub rows_affected: Option<usize>,
    /// Index of the first row in `rows`, relative to the whole result set.
    pub offset: usize,
    /// True when at least one more row exists past this page.
    pub has_more: bool,
    pub elapsed: std::time::Duration,
    pub error: Option<String>,
}

impl QueryResult {
    fn failed(message: String, elapsed: std::time::Duration) -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: None,
            offset: 0,
            has_more: false,
            elapsed,
            error: Some(message),
        }
    }
}

/// A column of a table, as reported by the engine's catalog/information
/// schema. Pure metadata — no rows.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub primary_key: bool,
}

/// A table and its columns, as listed by `spawn_schema`.
#[derive(Clone, Debug, PartialEq)]
pub struct TableInfo {
    /// Only postgres groups its tables by schema; empty for the others.
    pub schema: String,
    pub name: String,
    pub columns: Vec<ColumnInfo>,
}

/// Runs `sql` against the sqlite database at `db_path`, blocking the calling
/// thread, and returns the page starting at `offset`. Never panics: every
/// rusqlite error is captured into `QueryResult::error` instead of
/// propagating.
///
/// Production code goes through `spawn_query` instead, which also captures
/// an `InterruptHandle` for cancellation; this one stays around for tests
/// that want the open-and-query path without a worker thread.
#[cfg(test)]
pub fn run_sqlite_query(db_path: &str, sql: &str, offset: usize) -> QueryResult {
    let started = Instant::now();
    let conn = match Connection::open(db_path) {
        Ok(conn) => conn,
        Err(err) => {
            return QueryResult::failed(
                format!("No se pudo abrir {db_path}: {err}"),
                started.elapsed(),
            )
        }
    };
    run_sqlite(&conn, sql, started, offset)
}

fn run_sqlite(conn: &Connection, sql: &str, started: Instant, offset: usize) -> QueryResult {
    let mut stmt = match conn.prepare(sql) {
        Ok(stmt) => stmt,
        Err(err) => return QueryResult::failed(err.to_string(), started.elapsed()),
    };

    let columns: Vec<String> = stmt
        .column_names()
        .iter()
        .map(|name| name.to_string())
        .collect();

    if columns.is_empty() {
        // Not a row-returning statement: drop the prepared read and run it
        // as a command instead. Pagination does not apply here.
        drop(stmt);
        return match conn.execute(sql, []) {
            Ok(affected) => QueryResult {
                rows_affected: Some(affected),
                elapsed: started.elapsed(),
                ..QueryResult::default()
            },
            Err(err) => QueryResult::failed(err.to_string(), started.elapsed()),
        };
    }

    let column_count = columns.len();
    let mut cursor = match stmt.query([]) {
        Ok(rows) => rows,
        Err(err) => return QueryResult::failed(err.to_string(), started.elapsed()),
    };

    for _ in 0..offset {
        match cursor.next() {
            Ok(Some(_)) => {}
            Ok(None) => {
                return QueryResult {
                    columns,
                    offset,
                    elapsed: started.elapsed(),
                    ..QueryResult::default()
                }
            }
            Err(err) => return QueryResult::failed(err.to_string(), started.elapsed()),
        }
    }

    let mut rows = Vec::with_capacity(PAGE_SIZE);
    while rows.len() < PAGE_SIZE {
        match cursor.next() {
            Ok(Some(row)) => {
                let mut values = Vec::with_capacity(column_count);
                for index in 0..column_count {
                    match row.get_ref(index) {
                        Ok(value) => values.push(sqlite_value_to_string(value)),
                        Err(err) => return QueryResult::failed(err.to_string(), started.elapsed()),
                    }
                }
                rows.push(values);
            }
            Ok(None) => {
                return QueryResult {
                    columns,
                    rows,
                    offset,
                    has_more: false,
                    elapsed: started.elapsed(),
                    ..QueryResult::default()
                }
            }
            Err(err) => return QueryResult::failed(err.to_string(), started.elapsed()),
        }
    }

    // One more row, peeked but not collected, just to know if a next page exists.
    let has_more = matches!(cursor.next(), Ok(Some(_)));

    QueryResult {
        columns,
        rows,
        offset,
        has_more,
        elapsed: started.elapsed(),
        error: None,
        rows_affected: None,
    }
}

fn sqlite_value_to_string(value: ValueRef) -> String {
    match value {
        ValueRef::Null => String::from("NULL"),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(text) => String::from_utf8_lossy(text).into_owned(),
        ValueRef::Blob(blob) => format!("<blob {} bytes>", blob.len()),
    }
}

/// What the server said. The driver's own text for it is just "db error".
fn postgres_error(err: &postgres::Error) -> String {
    let Some(db) = err.as_db_error() else {
        return err.to_string();
    };
    let mut text = format!("{}: {}", db.severity(), db.message());
    if let Some(postgres::error::ErrorPosition::Original(at)) = db.position() {
        text.push_str(&format!(" (caracter {at})"));
    }
    for more in [db.detail(), db.hint()].into_iter().flatten() {
        text.push('\n');
        text.push_str(more);
    }
    text
}

fn run_postgres(
    client: &mut postgres::Client,
    sql: &str,
    started: Instant,
    offset: usize,
) -> QueryResult {
    let stmt = match client.prepare(sql) {
        Ok(stmt) => stmt,
        Err(err) => return QueryResult::failed(postgres_error(&err), started.elapsed()),
    };

    if stmt.columns().is_empty() {
        return match client.execute(&stmt, &[]) {
            Ok(affected) => QueryResult {
                rows_affected: Some(affected as usize),
                elapsed: started.elapsed(),
                ..QueryResult::default()
            },
            Err(err) => QueryResult::failed(postgres_error(&err), started.elapsed()),
        };
    }

    let columns: Vec<String> = stmt
        .columns()
        .iter()
        .map(|column| column.name().to_string())
        .collect();
    let column_count = columns.len();

    let mut cursor = match client.query_raw(&stmt, Vec::<i32>::new()) {
        Ok(rows) => rows,
        Err(err) => return QueryResult::failed(postgres_error(&err), started.elapsed()),
    };

    for _ in 0..offset {
        match cursor.next() {
            Ok(Some(_)) => {}
            Err(err) => return QueryResult::failed(postgres_error(&err), started.elapsed()),
            Ok(None) => {
                return QueryResult {
                    columns,
                    offset,
                    elapsed: started.elapsed(),
                    ..QueryResult::default()
                }
            }
        }
    }

    let mut rows = Vec::with_capacity(PAGE_SIZE);
    while rows.len() < PAGE_SIZE {
        match cursor.next() {
            Ok(Some(row)) => {
                let values = (0..column_count)
                    .map(|index| postgres_value_to_string(&row, index))
                    .collect();
                rows.push(values);
            }
            Err(err) => return QueryResult::failed(postgres_error(&err), started.elapsed()),
            Ok(None) => {
                return QueryResult {
                    columns,
                    rows,
                    offset,
                    has_more: false,
                    elapsed: started.elapsed(),
                    ..QueryResult::default()
                }
            }
        }
    }

    let has_more = matches!(cursor.next(), Ok(Some(_)));

    QueryResult {
        columns,
        rows,
        offset,
        has_more,
        elapsed: started.elapsed(),
        error: None,
        rows_affected: None,
    }
}

/// Renders one cell by matching the column's real postgres type, so a NULL
/// of a supported type still prints as `NULL` rather than being confused
/// with an unsupported type. Types outside this list (arrays, intervals,
/// network/geometric types, ...) render as `<TYPE no soportado>`.
fn postgres_value_to_string(row: &postgres::Row, index: usize) -> String {
    use postgres::types::Type;

    macro_rules! render {
        ($t:ty) => {
            match row.try_get::<_, Option<$t>>(index) {
                Ok(Some(value)) => value.to_string(),
                Ok(None) => String::from("NULL"),
                Err(err) => format!("<error: {err}>"),
            }
        };
    }

    let ty = row.columns()[index].type_().clone();
    match ty {
        Type::BOOL => render!(bool),
        Type::INT2 => render!(i16),
        Type::INT4 => render!(i32),
        Type::INT8 => render!(i64),
        Type::FLOAT4 => render!(f32),
        Type::FLOAT8 => render!(f64),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => render!(String),
        Type::UUID => render!(uuid::Uuid),
        Type::NUMERIC => render!(rust_decimal::Decimal),
        Type::DATE => render!(chrono::NaiveDate),
        Type::TIME => render!(chrono::NaiveTime),
        Type::TIMESTAMP => render!(chrono::NaiveDateTime),
        Type::TIMESTAMPTZ => render!(chrono::DateTime<chrono::Utc>),
        Type::JSON | Type::JSONB => render!(serde_json::Value),
        other => format!("<{} no soportado>", other.name()),
    }
}

fn run_mysql(conn: &mut mysql::Conn, sql: &str, started: Instant, offset: usize) -> QueryResult {
    let mut result = match conn.query_iter(sql) {
        Ok(result) => result,
        Err(err) => return QueryResult::failed(err.to_string(), started.elapsed()),
    };

    let columns: Vec<String> = result
        .columns()
        .as_ref()
        .iter()
        .map(|column| column.name_str().into_owned())
        .collect();

    if columns.is_empty() {
        // Drain so the OK packet's affected-rows count is final.
        for row in result.by_ref() {
            if let Err(err) = row {
                return QueryResult::failed(err.to_string(), started.elapsed());
            }
        }
        return QueryResult {
            rows_affected: Some(result.affected_rows() as usize),
            elapsed: started.elapsed(),
            ..QueryResult::default()
        };
    }

    let column_count = columns.len();
    let mut rows = Vec::with_capacity(PAGE_SIZE);
    let mut has_more = false;
    let mut seen = 0usize;
    for row_result in result.by_ref() {
        let row = match row_result {
            Ok(row) => row,
            Err(err) => return QueryResult::failed(err.to_string(), started.elapsed()),
        };
        if seen < offset {
            seen += 1;
            continue;
        }
        if rows.len() < PAGE_SIZE {
            let values = (0..column_count)
                .map(|index| {
                    row.as_ref(index)
                        .map(mysql_value_to_string)
                        .unwrap_or_else(|| String::from("NULL"))
                })
                .collect();
            rows.push(values);
        } else {
            has_more = true;
            break;
        }
    }

    QueryResult {
        columns,
        rows,
        offset,
        has_more,
        elapsed: started.elapsed(),
        error: None,
        rows_affected: None,
    }
}

/// Mysql's wire value is already untyped (`mysql::Value`), so unlike
/// postgres there is no per-type allowlist: every variant the protocol can
/// send is handled here.
fn mysql_value_to_string(value: &mysql::Value) -> String {
    use mysql::Value;
    match value {
        Value::NULL => String::from("NULL"),
        Value::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Value::Int(i) => i.to_string(),
        Value::UInt(u) => u.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Double(d) => d.to_string(),
        Value::Date(year, month, day, hour, minute, second, micro) => {
            if *hour == 0 && *minute == 0 && *second == 0 && *micro == 0 {
                format!("{year:04}-{month:02}-{day:02}")
            } else {
                format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
            }
        }
        Value::Time(negative, days, hours, minutes, seconds, _micro) => {
            let sign = if *negative { "-" } else { "" };
            let total_hours = *days * 24 + u32::from(*hours);
            format!("{sign}{total_hours:02}:{minutes:02}:{seconds:02}")
        }
    }
}

/// Lists every table and its columns for the active database/schema.
/// Sqlite has no information_schema, so it walks `sqlite_master` plus one
/// `PRAGMA table_info` per table instead.
fn sqlite_schema(conn: &Connection) -> Result<Vec<TableInfo>, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .map_err(|err| err.to_string())?;
    let table_names = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|err| err.to_string())?;

    let mut tables = Vec::with_capacity(table_names.len());
    for name in table_names {
        let quoted = format!("\"{}\"", name.replace('"', "\"\""));
        let mut column_stmt = conn
            .prepare(&format!("PRAGMA table_info({quoted})"))
            .map_err(|err| err.to_string())?;
        let columns = column_stmt
            .query_map([], |row| {
                Ok(ColumnInfo {
                    name: row.get(1)?,
                    data_type: row.get(2)?,
                    nullable: row.get::<_, i64>(3)? == 0,
                    primary_key: row.get::<_, i64>(5)? > 0,
                })
            })
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(|err| err.to_string())?;
        tables.push(TableInfo {
            schema: String::new(),
            name,
            columns,
        });
    }
    Ok(tables)
}

/// Every table and view of every schema the user can read. Goes to
/// `pg_catalog` instead of `information_schema`, whose constraint views get
/// slow on a server with many schemas.
fn postgres_schema(client: &mut postgres::Client) -> Result<Vec<TableInfo>, String> {
    let sql = "
        SELECT n.nspname::text, c.relname::text, a.attname::text,
               format_type(a.atttypid, a.atttypmod), NOT a.attnotnull,
               COALESCE(a.attnum = ANY (pk.conkey), false)
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_catalog.pg_attribute a
          ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
        LEFT JOIN pg_catalog.pg_constraint pk
          ON pk.conrelid = c.oid AND pk.contype = 'p'
        WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
          AND n.nspname <> 'information_schema' AND n.nspname !~ '^pg_'
          AND has_schema_privilege(n.oid, 'USAGE')
          AND has_any_column_privilege(c.oid, 'SELECT')
        ORDER BY n.nspname, c.relname, a.attnum";
    let rows = client.query(sql, &[]).map_err(|err| postgres_error(&err))?;
    Ok(group_columns_into_tables(rows.into_iter().map(|row| {
        let column = ColumnInfo {
            name: row.get(2),
            data_type: row.get(3),
            nullable: row.get(4),
            primary_key: row.get(5),
        };
        (row.get(0), row.get(1), column)
    })))
}

fn mysql_schema(conn: &mut mysql::Conn) -> Result<Vec<TableInfo>, String> {
    let sql = "
        SELECT c.TABLE_NAME, c.COLUMN_NAME, c.DATA_TYPE, c.IS_NULLABLE, c.COLUMN_KEY
        FROM information_schema.columns c
        WHERE c.TABLE_SCHEMA = DATABASE()
        ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION";
    let rows: Vec<(String, String, String, String, String)> =
        conn.query(sql).map_err(|err| err.to_string())?;
    Ok(group_columns_into_tables(rows.into_iter().map(
        |(table, column, data_type, is_nullable, key)| {
            (
                String::new(),
                table,
                ColumnInfo {
                    name: column,
                    data_type,
                    nullable: is_nullable == "YES",
                    primary_key: key == "PRI",
                },
            )
        },
    )))
}

/// Groups a `(schema, table, column)` stream already ordered by schema and
/// table into `TableInfo`s, shared by the postgres and mysql introspection
/// queries.
fn group_columns_into_tables(
    rows: impl Iterator<Item = (String, String, ColumnInfo)>,
) -> Vec<TableInfo> {
    let mut tables: Vec<TableInfo> = Vec::new();
    for (schema, table_name, column) in rows {
        match tables.last_mut() {
            Some(last) if last.schema == schema && last.name == table_name => {
                last.columns.push(column);
            }
            _ => tables.push(TableInfo {
                schema,
                name: table_name,
                columns: vec![column],
            }),
        }
    }
    tables
}

/// One schema load running on a worker thread, mirroring `InFlight` but for
/// a one-shot table/column listing instead of a paged query.
pub struct SchemaInFlight {
    receiver: Receiver<Result<Vec<TableInfo>, String>>,
}

impl SchemaInFlight {
    pub fn try_finish(&self) -> Option<Result<Vec<TableInfo>, String>> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(String::from(
                "El worker de esquema termino sin resultado",
            ))),
        }
    }
}

pub fn spawn_schema(engine: Engine, conn_string: String) -> SchemaInFlight {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = match engine {
            Engine::Sqlite => Connection::open(&conn_string)
                .map_err(|err| format!("No se pudo abrir {conn_string}: {err}"))
                .and_then(|conn| sqlite_schema(&conn)),
            Engine::Postgres => postgres_tls(&conn_string)
                .and_then(|(dsn, _insecure, tls)| {
                    postgres::Client::connect(&dsn, tls)
                        .map_err(|err| format!("No se pudo conectar: {}", error_chain(&err)))
                })
                .and_then(|mut client| postgres_schema(&mut client)),
            Engine::Mysql => mysql_connect(&conn_string)
                .map_err(|err| format!("No se pudo conectar: {err}"))
                .and_then(|mut conn| mysql_schema(&mut conn)),
        };
        let _ = sender.send(result);
    });
    SchemaInFlight { receiver }
}

/// How long a "probar conexion" attempt waits for the server before giving
/// up. Queries have no such limit (they can be cancelled); a test against a
/// mistyped host should fail fast instead of hanging on the TCP timeout.
const TEST_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

/// One connection test running on a worker thread: connect, ask the server
/// for its version, disconnect. `Ok` carries a short line to show the user.
pub struct TestInFlight {
    receiver: Receiver<Result<String, String>>,
}

impl TestInFlight {
    pub fn try_finish(&self) -> Option<Result<String, String>> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(String::from(
                "El worker de prueba termino sin resultado",
            ))),
        }
    }
}

pub fn spawn_test(engine: Engine, conn_string: String) -> TestInFlight {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(test_connection(engine, &conn_string));
    });
    TestInFlight { receiver }
}

/// Opens a connection the same way a query would (same TLS rules), but with
/// a connect timeout, and reports the server version. Never creates a
/// sqlite file: a path that does not exist yet is reported, not created.
pub fn test_connection(engine: Engine, conn_string: &str) -> Result<String, String> {
    match engine {
        Engine::Sqlite => {
            if !Path::new(conn_string).exists() {
                return Ok(String::from(
                    "El archivo no existe todavia: se crea con la primera consulta",
                ));
            }
            let conn = Connection::open_with_flags(
                conn_string,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(|err| format!("No se pudo abrir {conn_string}: {err}"))?;
            // Reading the catalog is what actually proves the file is a
            // sqlite database: opening alone succeeds on any readable file.
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|err| format!("No es una base sqlite valida: {err}"))?;
            let version: String = conn
                .query_row("SELECT sqlite_version()", [], |row| row.get(0))
                .map_err(|err| err.to_string())?;
            Ok(format!("SQLite {version}"))
        }
        Engine::Postgres => {
            let (dsn, _insecure, tls) = postgres_tls(conn_string)?;
            let mut config: postgres::Config = dsn
                .parse()
                .map_err(|err: postgres::Error| format!("Connection string invalido: {err}"))?;
            config.connect_timeout(TEST_CONNECT_TIMEOUT);
            let mut client = config
                .connect(tls)
                .map_err(|err| format!("No se pudo conectar: {}", error_chain(&err)))?;
            let row = client
                .query_one("SELECT version()", &[])
                .map_err(|err| err.to_string())?;
            let version: String = row.get(0);
            Ok(short_version(&version))
        }
        Engine::Mysql => {
            let (clean, insecure) = extract_tls_insecure_flag(conn_string);
            let opts = mysql::Opts::from_url(&clean)
                .map_err(|err| format!("Connection string invalido: {err}"))?;
            let plain =
                mysql::OptsBuilder::from_opts(opts).tcp_connect_timeout(Some(TEST_CONNECT_TIMEOUT));
            let ssl_opts = mysql::SslOpts::default().with_danger_accept_invalid_certs(insecure);
            let mut conn = match mysql::Conn::new(plain.clone().ssl_opts(ssl_opts)) {
                Ok(conn) => conn,
                Err(mysql::Error::DriverError(mysql::DriverError::TlsNotSupported)) => {
                    mysql::Conn::new(plain).map_err(|err| format!("No se pudo conectar: {err}"))?
                }
                Err(err) => return Err(format!("No se pudo conectar: {err}")),
            };
            let version: Option<String> = conn
                .query_first("SELECT VERSION()")
                .map_err(|err| err.to_string())?;
            Ok(format!("MySQL {}", version.unwrap_or_default()))
        }
    }
}

/// An error with its causes appended. The postgres driver's own message
/// for a failed connect is just "error connecting to server"; the reason
/// (refused, timed out, bad password, unknown host) is in the source chain.
fn error_chain(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// `SELECT version()` on postgres returns a full build line ("PostgreSQL
/// 16.2 on x86_64-pc-linux-gnu, compiled by gcc..."); keep the first two
/// words, which is all a one-line status has room for.
fn short_version(full: &str) -> String {
    full.split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Pulls a `sslinsecure=true` flag out of a connection string before handing
/// the rest to the postgres/mysql URL parsers, which both reject any query
/// parameter they do not recognize themselves. The flag skips certificate
/// validation on an otherwise-encrypted connection — for a self-signed or
/// internal-CA server, not a replacement for a trusted certificate.
fn extract_tls_insecure_flag(conn_string: &str) -> (String, bool) {
    let Some((base, query)) = conn_string.split_once('?') else {
        return (conn_string.to_string(), false);
    };
    let mut insecure = false;
    let mut kept = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key.eq_ignore_ascii_case("sslinsecure") {
            insecure = value.eq_ignore_ascii_case("true") || value == "1";
        } else {
            kept.push(pair);
        }
    }
    let cleaned = if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    (cleaned, insecure)
}

/// Installs a process-wide rustls crypto provider exactly once. Needed
/// because this binary ends up with more than one backend compiled in at
/// once (`ring` via mysql's TLS feature, `aws-lc-rs` via reqwest/postgres),
/// and rustls refuses to guess between them without an explicit pick.
fn ensure_rustls_crypto_provider() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Accepts any server certificate but still checks the handshake signature
/// against it — the same "encrypt, don't verify who signed it" shape as
/// curl's `-k` or Go's `InsecureSkipVerify`. Only reachable via the
/// `sslinsecure=true` connection-string flag.
#[derive(Debug)]
struct InsecurePostgresVerifier(Arc<rustls::client::WebPkiServerVerifier>);

impl rustls::client::danger::ServerCertVerifier for InsecurePostgresVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// Builds the TLS connector passed to every postgres connect attempt.
/// `sslmode` in the connection string (default `prefer`, parsed by
/// tokio-postgres itself) decides whether TLS is attempted or required at
/// all; this only decides how a handshake, once attempted, validates the
/// server's certificate.
fn build_postgres_tls(insecure: bool) -> Result<postgres_rustls::MakeTlsConnector, String> {
    ensure_rustls_crypto_provider();

    let mut root_store = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = root_store.add(cert);
    }
    let root_store = Arc::new(root_store);

    let config = if insecure {
        let verifier = rustls::client::WebPkiServerVerifier::builder(Arc::clone(&root_store))
            .build()
            .map_err(|err| err.to_string())?;
        rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecurePostgresVerifier(verifier)))
            .with_no_client_auth()
    } else {
        rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth()
    };

    Ok(postgres_rustls::MakeTlsConnector::new(
        tokio_rustls::TlsConnector::from(Arc::new(config)),
    ))
}

/// Strips the `sslinsecure` flag from `conn_string` and pairs the rest with
/// a matching TLS connector, for the three places that open a postgres
/// connection: running a query, loading its schema, and cancelling it.
fn postgres_tls(
    conn_string: &str,
) -> Result<(String, bool, postgres_rustls::MakeTlsConnector), String> {
    let (clean, insecure) = extract_tls_insecure_flag(conn_string);
    let connector = build_postgres_tls(insecure)?;
    Ok((clean, insecure, connector))
}

/// Connects with TLS requested first; if the server reports it does not
/// support TLS, retries in plain text rather than failing outright — the
/// same "prefer" behavior postgres gets from tokio-postgres directly,
/// reimplemented here because the mysql crate only offers "require" (hard
/// error if unsupported) or "never attempt".
fn mysql_connect(conn_string: &str) -> mysql::Result<mysql::Conn> {
    let (clean, insecure) = extract_tls_insecure_flag(conn_string);
    let opts = mysql::Opts::from_url(&clean)?;
    let ssl_opts = mysql::SslOpts::default().with_danger_accept_invalid_certs(insecure);
    let with_tls = mysql::OptsBuilder::from_opts(opts.clone()).ssl_opts(ssl_opts);
    match mysql::Conn::new(with_tls) {
        Ok(conn) => Ok(conn),
        Err(mysql::Error::DriverError(mysql::DriverError::TlsNotSupported)) => {
            mysql::Conn::new(opts)
        }
        Err(err) => Err(err),
    }
}

/// However a query in flight gets cancelled, per engine. Sqlite aborts the
/// statement directly; postgres opens a side connection carrying the
/// backend's cancellation secret; mysql opens a side connection and issues
/// `KILL QUERY` against the connection id captured when the query started.
/// The mysql path needs the `KILL QUERY` privilege — a best-effort rather
/// than a protocol-level guarantee like the other two.
enum Canceler {
    Sqlite(InterruptHandle),
    Postgres {
        token: postgres::CancelToken,
        insecure: bool,
    },
    Mysql {
        dsn: String,
        connection_id: u64,
    },
}

impl Canceler {
    fn cancel(&self) {
        match self {
            Canceler::Sqlite(handle) => handle.interrupt(),
            Canceler::Postgres { token, insecure } => {
                if let Ok(tls) = build_postgres_tls(*insecure) {
                    let _ = token.cancel_query(tls);
                }
            }
            Canceler::Mysql { dsn, connection_id } => {
                if let Ok(mut killer) = mysql_connect(dsn) {
                    let _ = killer.query_drop(format!("KILL QUERY {connection_id}"));
                }
            }
        }
    }
}

/// A query running on a worker thread. Dropping it abandons the query: the
/// thread finishes on its own and its result is discarded. Mirrors
/// `http::InFlight`, plus `cancel`, which HTTP never needed since a stuck
/// request is far rarer than a slow query.
pub struct InFlight {
    pub started: Instant,
    receiver: Receiver<QueryResult>,
    canceler: Arc<Mutex<Option<Canceler>>>,
}

impl InFlight {
    /// Non-blocking: `Some` once the worker is done.
    pub fn try_finish(&self) -> Option<QueryResult> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(QueryResult::failed(
                String::from("El worker SQL termino sin resultado"),
                self.started.elapsed(),
            )),
        }
    }

    /// Asks the engine to abort the statement in flight. A no-op if the
    /// connection has not finished opening yet or the query already ended;
    /// `try_finish` still delivers whatever result follows.
    pub fn cancel(&self) {
        if let Some(canceler) = self.canceler.lock().unwrap().as_ref() {
            canceler.cancel();
        }
    }
}

fn open_sqlite(path: &str, read_only: bool) -> rusqlite::Result<Connection> {
    if read_only {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    } else {
        Connection::open(path)
    }
}

/// Makes everything that runs on this connection from now on read-only. The
/// server enforces it: nothing here tries to understand the query.
fn postgres_read_only(client: &mut postgres::Client) -> Result<(), String> {
    // An open transaction rather than a session setting: it also holds
    // behind a pooler, and it is rolled back when the connection closes.
    client
        .batch_execute("BEGIN TRANSACTION READ ONLY")
        .map_err(|err| format!("No se pudo activar solo lectura: {}", postgres_error(&err)))
}

fn mysql_read_only(conn: &mut mysql::Conn) -> Result<(), String> {
    // The session setting still holds if the query ends the transaction.
    conn.query_drop("SET SESSION TRANSACTION READ ONLY")
        .and_then(|()| conn.query_drop("START TRANSACTION READ ONLY"))
        .map_err(|err| format!("No se pudo activar solo lectura: {err}"))
}

/// The engines word it differently; say where the limit comes from.
fn explain_read_only(mut result: QueryResult) -> QueryResult {
    if let Some(error) = result.error.as_mut() {
        let lower = error.to_lowercase();
        if ["read-only", "read only", "readonly"]
            .iter()
            .any(|words| lower.contains(words))
        {
            error.push_str(
                "\n\nEsta conexion esta en solo lectura. Se cambia con e sobre el entorno.",
            );
        }
    }
    result
}

/// `read_only` has the engine reject any statement that would change
/// something; if that cannot be set up, the query does not run at all.
pub fn spawn_query(
    engine: Engine,
    worker_conn_string: String,
    sql: String,
    offset: usize,
    read_only: bool,
) -> InFlight {
    let (sender, receiver) = mpsc::channel();
    let canceler: Arc<Mutex<Option<Canceler>>> = Arc::new(Mutex::new(None));
    let canceler_for_worker = Arc::clone(&canceler);
    thread::spawn(move || {
        let started = Instant::now();
        let result = match engine {
            Engine::Sqlite => match open_sqlite(&worker_conn_string, read_only) {
                Ok(conn) => {
                    *canceler_for_worker.lock().unwrap() =
                        Some(Canceler::Sqlite(conn.get_interrupt_handle()));
                    run_sqlite(&conn, &sql, started, offset)
                }
                Err(err) => QueryResult::failed(
                    format!("No se pudo abrir {worker_conn_string}: {err}"),
                    started.elapsed(),
                ),
            },
            Engine::Postgres => match postgres_tls(&worker_conn_string) {
                Ok((dsn, insecure, tls)) => match postgres::Client::connect(&dsn, tls) {
                    Ok(mut client) => {
                        *canceler_for_worker.lock().unwrap() = Some(Canceler::Postgres {
                            token: client.cancel_token(),
                            insecure,
                        });
                        let ready = if read_only {
                            postgres_read_only(&mut client)
                        } else {
                            Ok(())
                        };
                        match ready {
                            Ok(()) => run_postgres(&mut client, &sql, started, offset),
                            Err(err) => QueryResult::failed(err, started.elapsed()),
                        }
                    }
                    Err(err) => QueryResult::failed(
                        format!("No se pudo conectar: {}", error_chain(&err)),
                        started.elapsed(),
                    ),
                },
                Err(err) => QueryResult::failed(err, started.elapsed()),
            },
            Engine::Mysql => match mysql_connect(&worker_conn_string) {
                Ok(mut conn) => {
                    if let Ok(Some(id)) = conn.query_first::<u64, _>("SELECT CONNECTION_ID()") {
                        *canceler_for_worker.lock().unwrap() = Some(Canceler::Mysql {
                            dsn: worker_conn_string.clone(),
                            connection_id: id,
                        });
                    }
                    let ready = if read_only {
                        mysql_read_only(&mut conn)
                    } else {
                        Ok(())
                    };
                    match ready {
                        Ok(()) => run_mysql(&mut conn, &sql, started, offset),
                        Err(err) => QueryResult::failed(err, started.elapsed()),
                    }
                }
                Err(err) => {
                    QueryResult::failed(format!("No se pudo conectar: {err}"), started.elapsed())
                }
            },
        };
        let result = if read_only {
            explain_read_only(result)
        } else {
            result
        };
        let _ = sender.send(result);
    });
    InFlight {
        started: Instant::now(),
        receiver,
        canceler,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_conn() -> Connection {
        Connection::open_in_memory().expect("in-memory sqlite")
    }

    #[test]
    fn select_returns_columns_and_rows() {
        let conn = memory_conn();
        conn.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO users (name) VALUES ('ana'), ('beto');",
        )
        .unwrap();

        let result = run_sqlite(
            &conn,
            "SELECT id, name FROM users ORDER BY id",
            Instant::now(),
            0,
        );

        assert_eq!(result.columns, vec!["id", "name"]);
        assert_eq!(result.rows, vec![vec!["1", "ana"], vec!["2", "beto"]]);
        assert!(result.error.is_none());
        assert!(result.rows_affected.is_none());
        assert!(!result.has_more);
        assert_eq!(result.offset, 0);
    }

    #[test]
    fn insert_reports_rows_affected() {
        let conn = memory_conn();
        conn.execute_batch("CREATE TABLE t (id INTEGER)").unwrap();

        let result = run_sqlite(
            &conn,
            "INSERT INTO t (id) VALUES (1), (2), (3)",
            Instant::now(),
            0,
        );

        assert_eq!(result.rows_affected, Some(3));
        assert!(result.columns.is_empty());
        assert!(result.error.is_none());
    }

    #[test]
    fn invalid_sql_is_captured_as_error() {
        let conn = memory_conn();

        let result = run_sqlite(&conn, "SELEC * FROM nowhere", Instant::now(), 0);

        assert!(result.error.is_some());
    }

    #[test]
    fn null_and_blob_values_render_without_panicking() {
        let conn = memory_conn();
        conn.execute_batch(
            "CREATE TABLE t (a INTEGER, b BLOB);
             INSERT INTO t (a, b) VALUES (NULL, X'0102');",
        )
        .unwrap();

        let result = run_sqlite(&conn, "SELECT a, b FROM t", Instant::now(), 0);

        assert_eq!(
            result.rows,
            vec![vec![String::from("NULL"), String::from("<blob 2 bytes>")]]
        );
    }

    #[test]
    fn opening_a_directory_as_a_database_is_captured_as_error() {
        // A directory always exists, so this fails on sqlite trying to read
        // it as a database file rather than on a flaky missing-path check.
        let dir = std::env::temp_dir();
        let result = run_sqlite_query(dir.to_str().unwrap(), "SELECT 1", 0);
        assert!(result.error.is_some());
    }

    #[test]
    fn large_result_is_paged_instead_of_collected_whole() {
        let conn = memory_conn();
        conn.execute_batch(
            "CREATE TABLE t (n INTEGER);
             WITH RECURSIVE gen(n) AS (
                 SELECT 1 UNION ALL SELECT n + 1 FROM gen WHERE n < 500
             )
             INSERT INTO t SELECT n FROM gen;",
        )
        .unwrap();

        let first = run_sqlite(&conn, "SELECT n FROM t ORDER BY n", Instant::now(), 0);
        assert_eq!(first.rows.len(), PAGE_SIZE);
        assert!(first.has_more);
        assert_eq!(first.rows[0][0], "1");

        let second = run_sqlite(
            &conn,
            "SELECT n FROM t ORDER BY n",
            Instant::now(),
            PAGE_SIZE,
        );
        assert_eq!(second.rows.len(), PAGE_SIZE);
        assert!(second.has_more);
        assert_eq!(second.rows[0][0], (PAGE_SIZE + 1).to_string());

        let last = run_sqlite(&conn, "SELECT n FROM t ORDER BY n", Instant::now(), 400);
        assert_eq!(last.rows.len(), 100);
        assert!(!last.has_more);
    }

    #[test]
    fn cancel_interrupts_a_running_query() {
        // A single aggregate row, but it cannot be produced until the whole
        // 100-million-step recursion finishes — plenty of time to interrupt
        // it mid-computation, before `cursor.next()` ever returns.
        let in_flight = spawn_query(
            Engine::Sqlite,
            String::from(":memory:"),
            String::from(
                "SELECT COUNT(*) FROM (
                     WITH RECURSIVE cnt(x) AS (
                         SELECT 0 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100000000
                     )
                     SELECT x FROM cnt
                 )",
            ),
            0,
            false,
        );
        thread::sleep(Duration::from_millis(50));
        in_flight.cancel();

        let mut result = None;
        for _ in 0..200 {
            if let Some(found) = in_flight.try_finish() {
                result = Some(found);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let result = result.expect("the worker should finish shortly after being interrupted");
        assert!(result.error.is_some());
    }

    #[test]
    fn engine_parse_accepts_known_aliases_and_rejects_unknown_text() {
        assert_eq!(Engine::parse("sqlite"), Some(Engine::Sqlite));
        assert_eq!(Engine::parse("PostgreSQL"), Some(Engine::Postgres));
        assert_eq!(Engine::parse(" mysql "), Some(Engine::Mysql));
        assert_eq!(Engine::parse("oracle"), None);
    }

    #[test]
    fn engine_from_stored_falls_back_to_sqlite() {
        assert_eq!(Engine::from_stored(""), Engine::Sqlite);
        assert_eq!(Engine::from_stored("unknown"), Engine::Sqlite);
        assert_eq!(Engine::from_stored("mysql"), Engine::Mysql);
    }

    fn run(engine: Engine, dsn: &str, sql: &str, read_only: bool) -> QueryResult {
        let query = spawn_query(engine, dsn.to_string(), sql.to_string(), 0, read_only);
        loop {
            if let Some(result) = query.try_finish() {
                return result;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Every statement fails in read-only mode and leaves the table alone.
    fn assert_read_only(engine: Engine, dsn: &str, extra: &[&str]) {
        for sql in [
            "DROP TABLE IF EXISTS mdnav_ro",
            "CREATE TABLE mdnav_ro (n int)",
            "INSERT INTO mdnav_ro VALUES (1), (2)",
        ] {
            assert_eq!(run(engine, dsn, sql, false).error, None, "{sql}");
        }
        let common = [
            "DELETE FROM mdnav_ro",
            "UPDATE mdnav_ro SET n = 9",
            "INSERT INTO mdnav_ro VALUES (3)",
            "DROP TABLE mdnav_ro",
            "ALTER TABLE mdnav_ro ADD COLUMN m int",
            "CREATE TABLE mdnav_ro2 (n int)",
        ];
        for sql in common.iter().chain(extra) {
            let error = run(engine, dsn, sql, true).error;
            assert!(
                error.as_ref().is_some_and(|e| e.contains("solo lectura")),
                "{sql}: {error:?}"
            );
        }
        let left = run(engine, dsn, "SELECT n FROM mdnav_ro ORDER BY n", true);
        assert_eq!(left.rows, [["1"], ["2"]]);
        assert_eq!(run(engine, dsn, "DROP TABLE mdnav_ro", false).error, None);
    }

    #[test]
    fn sqlite_read_only_rejects_every_change() {
        let path = std::env::temp_dir().join(format!("mdnav-ro-{}.sqlite", std::process::id()));
        let dsn = path.to_string_lossy().into_owned();
        let _ = std::fs::remove_file(&path);
        // A missing file is an error, not an empty database.
        assert!(run(Engine::Sqlite, &dsn, "SELECT 1", true).error.is_some());
        assert!(!path.exists());
        assert_read_only(Engine::Sqlite, &dsn, &[]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    #[ignore]
    fn postgres_read_only_rejects_every_change() {
        let dsn = std::env::var("MDNAV_TEST_POSTGRES").unwrap();
        assert_read_only(
            Engine::Postgres,
            &dsn,
            &[
                "TRUNCATE mdnav_ro",
                "WITH gone AS (DELETE FROM mdnav_ro RETURNING n) SELECT * FROM gone",
                "EXPLAIN ANALYZE DELETE FROM mdnav_ro",
                "DO $$ BEGIN DELETE FROM mdnav_ro; END $$",
            ],
        );
        let typo = run(Engine::Postgres, &dsn, "SELECT * FROM no_existe", false);
        assert!(typo.error.unwrap().contains("\"no_existe\" does not exist"));
    }

    /// `MDNAV_TEST_MYSQL=mysql://... cargo test -- --ignored mysql`
    #[test]
    #[ignore]
    fn mysql_read_only_rejects_every_change() {
        let dsn = std::env::var("MDNAV_TEST_MYSQL").unwrap();
        assert_read_only(Engine::Mysql, &dsn, &["TRUNCATE mdnav_ro"]);
        // Only the first statement's outcome is reported: look at the data.
        for sql in [
            "CREATE TABLE mdnav_ro3 (n int)",
            "INSERT INTO mdnav_ro3 VALUES (1)",
        ] {
            assert_eq!(run(Engine::Mysql, &dsn, sql, false).error, None);
        }
        run(Engine::Mysql, &dsn, "COMMIT; DELETE FROM mdnav_ro3", true);
        let left = run(Engine::Mysql, &dsn, "SELECT n FROM mdnav_ro3", true);
        assert_eq!(left.rows, [["1"]]);
        run(Engine::Mysql, &dsn, "DROP TABLE mdnav_ro3", false);
    }

    /// Needs a throwaway server:
    /// `MDNAV_TEST_POSTGRES=postgres://... cargo test -- --ignored postgres`
    #[test]
    #[ignore]
    fn postgres_schema_lists_every_readable_schema() {
        let dsn = std::env::var("MDNAV_TEST_POSTGRES").unwrap();
        let mut client = postgres::Client::connect(&dsn, postgres::NoTls).unwrap();
        client
            .batch_execute(
                "DROP SCHEMA IF EXISTS mdnav_a CASCADE; DROP SCHEMA IF EXISTS mdnav_b CASCADE;
                 DROP SCHEMA IF EXISTS mdnav_c CASCADE; DROP ROLE IF EXISTS mdnav_reader;
                 CREATE SCHEMA mdnav_a; CREATE SCHEMA mdnav_b; CREATE SCHEMA mdnav_c;
                 CREATE TABLE mdnav_a.t (x int, y varchar(10) NOT NULL, z int, PRIMARY KEY (z, x));
                 ALTER TABLE mdnav_a.t DROP COLUMN y;
                 CREATE TABLE mdnav_b.t (n text);
                 CREATE VIEW mdnav_b.v AS SELECT n FROM mdnav_b.t;
                 CREATE TABLE mdnav_c.hidden (n int);
                 CREATE ROLE mdnav_reader; GRANT USAGE ON SCHEMA mdnav_a, mdnav_b TO mdnav_reader;
                 GRANT SELECT ON ALL TABLES IN SCHEMA mdnav_a, mdnav_b TO mdnav_reader;
                 SET ROLE mdnav_reader;",
            )
            .unwrap();

        let tables = postgres_schema(&mut client).unwrap();

        let names: Vec<_> = tables
            .iter()
            .filter(|t| t.schema.starts_with("mdnav_"))
            .map(|t| (t.schema.as_str(), t.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [("mdnav_a", "t"), ("mdnav_b", "t"), ("mdnav_b", "v")]
        );
        assert!(tables.iter().all(|t| !t.schema.starts_with("pg_")));
        let t = tables.iter().find(|t| t.schema == "mdnav_a").unwrap();
        assert_eq!(t.columns.len(), 2);
        assert!(t.columns.iter().all(|c| c.primary_key && !c.nullable));
        assert_eq!(t.columns[0].data_type, "integer");
    }

    #[test]
    fn sqlite_schema_lists_tables_and_columns_with_primary_keys() {
        let conn = memory_conn();
        conn.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE posts (id INTEGER PRIMARY KEY, user_id INTEGER);",
        )
        .unwrap();

        let tables = sqlite_schema(&conn).unwrap();

        assert_eq!(tables.len(), 2);
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let id_column = users.columns.iter().find(|c| c.name == "id").unwrap();
        assert!(id_column.primary_key);
        let name_column = users.columns.iter().find(|c| c.name == "name").unwrap();
        assert!(!name_column.nullable);
        assert!(!name_column.primary_key);
    }

    #[test]
    fn test_connection_reports_sqlite_version_and_never_creates_a_file() {
        let dir = std::env::temp_dir().join(format!("mdnav-sql-test-conn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let missing = dir.join("no-existe.sqlite");
        let message = test_connection(Engine::Sqlite, &missing.to_string_lossy()).unwrap();
        assert!(message.contains("no existe"));
        assert!(!missing.exists());

        let real = dir.join("real.sqlite");
        init_example_db(&real).unwrap();
        let message = test_connection(Engine::Sqlite, &real.to_string_lossy()).unwrap();
        assert!(message.starts_with("SQLite "));

        let garbage = dir.join("texto.sqlite");
        std::fs::write(&garbage, "esto no es una base de datos, es texto plano").unwrap();
        assert!(test_connection(Engine::Sqlite, &garbage.to_string_lossy()).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_connection_rejects_a_malformed_connection_string() {
        assert!(test_connection(Engine::Postgres, "esto no es una url").is_err());
        assert!(test_connection(Engine::Mysql, "esto no es una url").is_err());
    }

    #[test]
    fn short_version_keeps_engine_and_number() {
        assert_eq!(
            short_version("PostgreSQL 16.2 on x86_64-pc-linux-gnu, compiled by gcc"),
            "PostgreSQL 16.2"
        );
    }

    #[test]
    fn extract_tls_insecure_flag_strips_the_param_and_keeps_the_rest() {
        let (clean, insecure) =
            extract_tls_insecure_flag("postgres://u:p@host/db?sslinsecure=true&x=1");
        assert_eq!(clean, "postgres://u:p@host/db?x=1");
        assert!(insecure);

        let (clean, insecure) = extract_tls_insecure_flag("postgres://u:p@host/db");
        assert_eq!(clean, "postgres://u:p@host/db");
        assert!(!insecure);

        let (clean, insecure) = extract_tls_insecure_flag("mysql://u:p@host/db?sslinsecure=1");
        assert_eq!(clean, "mysql://u:p@host/db");
        assert!(insecure);

        let (clean, insecure) = extract_tls_insecure_flag("mysql://u:p@host/db?SSLInsecure=FALSE");
        assert_eq!(clean, "mysql://u:p@host/db");
        assert!(!insecure);
    }

    #[test]
    fn mysql_value_renders_every_variant() {
        use mysql::Value;
        assert_eq!(mysql_value_to_string(&Value::NULL), "NULL");
        assert_eq!(
            mysql_value_to_string(&Value::Bytes(b"hola".to_vec())),
            "hola"
        );
        assert_eq!(mysql_value_to_string(&Value::Int(-5)), "-5");
        assert_eq!(mysql_value_to_string(&Value::UInt(5)), "5");
        assert_eq!(
            mysql_value_to_string(&Value::Date(2024, 1, 2, 0, 0, 0, 0)),
            "2024-01-02"
        );
        assert_eq!(
            mysql_value_to_string(&Value::Date(2024, 1, 2, 3, 4, 5, 0)),
            "2024-01-02 03:04:05"
        );
        assert_eq!(
            mysql_value_to_string(&Value::Time(false, 0, 1, 2, 3, 0)),
            "01:02:03"
        );
    }
}
