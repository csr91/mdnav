//! Connection form of the `:@sql` studio: the one popup used to create a
//! connection, add an environment to it, or edit an environment's value.
//!
//! On disk an environment is still a single string (a sqlite path or a
//! `postgres://` / `mysql://` URL) — this file only splits that string into
//! fields for editing and joins them back. Nothing here touches the disk or
//! the network: `sql_studio.rs` persists the result and `sql.rs` tests it.
//!
//! A value the splitter does not understand (a postgres `key=value` DSN, or
//! anything hand-written in an unusual shape) is never rewritten: the form
//! falls back to a single free-text field holding it verbatim.

use std::path::PathBuf;

use crate::{
    sql::{Engine, TestInFlight},
    sql_studio::SqlEnvironmentEntry,
};

const ENGINES: [Engine; 3] = [Engine::Postgres, Engine::Mysql, Engine::Sqlite];

/// What `sslmode` the form writes for postgres. Mysql has no equivalent in
/// its URL: `sql::mysql_connect` always behaves like `Auto`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TlsMode {
    /// No `sslmode` parameter: the driver default, TLS if the server offers it.
    #[default]
    Auto,
    Require,
    Disable,
}

impl TlsMode {
    const ALL: [TlsMode; 3] = [TlsMode::Auto, TlsMode::Require, TlsMode::Disable];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Auto => "auto (TLS si el servidor lo ofrece)",
            Self::Require => "obligatorio",
            Self::Disable => "desactivado",
        }
    }
}

/// A `postgres://` or `mysql://` URL split into its editable parts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConnParts {
    pub host: String,
    pub port: String,
    pub user: String,
    pub password: String,
    pub database: String,
    pub tls: TlsMode,
    /// False writes `sslinsecure=true`: encrypted, certificate not validated.
    pub verify_cert: bool,
    /// Query parameters the form has no field for, kept verbatim.
    pub extra_params: String,
}

impl Default for ConnParts {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: String::new(),
            user: String::new(),
            password: String::new(),
            database: String::new(),
            tls: TlsMode::Auto,
            verify_cert: true,
            extra_params: String::new(),
        }
    }
}

fn default_port(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => "5432",
        Engine::Mysql => "3306",
        Engine::Sqlite => "",
    }
}

fn scheme(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => "postgres",
        Engine::Mysql => "mysql",
        Engine::Sqlite => "sqlite",
    }
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(value) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Splits a `postgres://`, `postgresql://` or `mysql://` URL. `None` for
/// anything else, so the caller can keep the text as-is instead of guessing.
pub fn parse_conn_url(value: &str) -> Option<(Engine, ConnParts)> {
    let (scheme, rest) = value.trim().split_once("://")?;
    let engine = match scheme.to_lowercase().as_str() {
        "postgres" | "postgresql" => Engine::Postgres,
        "mysql" => Engine::Mysql,
        _ => return None,
    };
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, database) = rest.split_once('/').unwrap_or((rest, ""));
    // The last '@' splits credentials from the host: an unescaped '@' inside
    // a password is common in hand-written strings.
    let (userinfo, hostport) = authority.rsplit_once('@').unwrap_or(("", authority));
    let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let (host, port) = if let Some(bracketed) = hostport.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']')?;
        (host, after.strip_prefix(':').unwrap_or(""))
    } else {
        hostport.rsplit_once(':').unwrap_or((hostport, ""))
    };
    if !port.is_empty() && !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    let mut parts = ConnParts {
        host: percent_decode(host),
        port: port.to_string(),
        user: percent_decode(user),
        password: percent_decode(password),
        database: percent_decode(database),
        ..ConnParts::default()
    };
    let mut extra = Vec::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, val) = pair.split_once('=').unwrap_or((pair, ""));
        if key.eq_ignore_ascii_case("sslinsecure") {
            parts.verify_cert = !(val.eq_ignore_ascii_case("true") || val == "1");
        } else if engine == Engine::Postgres && key == "sslmode" && val == "require" {
            parts.tls = TlsMode::Require;
        } else if engine == Engine::Postgres && key == "sslmode" && val == "disable" {
            parts.tls = TlsMode::Disable;
        } else if engine == Engine::Postgres && key == "sslmode" && val == "prefer" {
            parts.tls = TlsMode::Auto;
        } else {
            extra.push(pair);
        }
    }
    parts.extra_params = extra.join("&");
    Some((engine, parts))
}

/// The inverse of `parse_conn_url`. User, password and database are
/// percent-encoded, so a password with `@`, `/` or `:` survives.
pub fn build_conn_url(engine: Engine, parts: &ConnParts) -> String {
    let mut url = format!("{}://", scheme(engine));
    let user = parts.user.trim();
    if !user.is_empty() || !parts.password.is_empty() {
        url.push_str(&percent_encode(user));
        if !parts.password.is_empty() {
            url.push(':');
            url.push_str(&percent_encode(&parts.password));
        }
        url.push('@');
    }
    let host = parts.host.trim();
    if host.contains(':') {
        url.push_str(&format!("[{host}]"));
    } else {
        url.push_str(host);
    }
    let port = parts.port.trim();
    if !port.is_empty() {
        url.push(':');
        url.push_str(port);
    }

    let mut params = Vec::new();
    if !parts.extra_params.is_empty() {
        params.push(parts.extra_params.clone());
    }
    if engine == Engine::Postgres {
        match parts.tls {
            TlsMode::Auto => {}
            TlsMode::Require => params.push(String::from("sslmode=require")),
            TlsMode::Disable => params.push(String::from("sslmode=disable")),
        }
    }
    if !parts.verify_cert {
        params.push(String::from("sslinsecure=true"));
    }

    let database = parts.database.trim();
    if !database.is_empty() || !params.is_empty() {
        url.push('/');
        url.push_str(&percent_encode(database));
    }
    if !params.is_empty() {
        url.push('?');
        url.push_str(&params.join("&"));
    }
    url
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SqlFormMode {
    NewConnection,
    NewEnvironment {
        connection_dir: PathBuf,
        connection_name: String,
    },
    EditEnvironment {
        connection_dir: PathBuf,
        connection_name: String,
        env_name: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqlFormField {
    Name,
    Engine,
    /// The whole value as one text: a sqlite path, or a connection string
    /// the form could not split.
    Value,
    Host,
    Port,
    User,
    Password,
    Database,
    Tls,
    VerifyCert,
    Secret,
    ReadOnly,
}

pub enum SqlFormTest {
    Running(TestInFlight),
    Passed(String),
    Failed(String),
}

pub struct SqlConnForm {
    pub mode: SqlFormMode,
    pub engine: Engine,
    /// Connection name when creating a connection, environment name when
    /// adding an environment. Unused when editing.
    pub name: String,
    pub value: String,
    pub parts: ConnParts,
    pub secret: bool,
    pub read_only: bool,
    /// True when an existing value could not be split into `parts`.
    pub raw: bool,
    pub focus: usize,
    pub reveal_password: bool,
    pub test: Option<SqlFormTest>,
    pub error: Option<String>,
}

impl SqlConnForm {
    fn blank(mode: SqlFormMode, engine: Engine) -> Self {
        Self {
            mode,
            engine,
            name: String::new(),
            value: String::new(),
            parts: ConnParts {
                host: String::from("localhost"),
                port: default_port(engine).to_string(),
                ..ConnParts::default()
            },
            // A server connection string almost always carries a password,
            // so it stays out of `connection.toml` unless the user opts out.
            secret: engine != Engine::Sqlite,
            read_only: false,
            raw: false,
            focus: 0,
            reveal_password: false,
            test: None,
            error: None,
        }
    }

    pub fn new_connection() -> Self {
        Self::blank(SqlFormMode::NewConnection, Engine::Postgres)
    }

    pub fn new_environment(
        connection_dir: PathBuf,
        connection_name: String,
        engine: Engine,
    ) -> Self {
        Self::blank(
            SqlFormMode::NewEnvironment {
                connection_dir,
                connection_name,
            },
            engine,
        )
    }

    pub fn edit_environment(
        connection_dir: PathBuf,
        connection_name: String,
        engine: Engine,
        environment: &SqlEnvironmentEntry,
    ) -> Self {
        let mut form = Self::blank(
            SqlFormMode::EditEnvironment {
                connection_dir,
                connection_name,
                env_name: environment.name.clone(),
            },
            engine,
        );
        form.secret = environment.secret;
        form.read_only = environment.read_only;
        if engine == Engine::Sqlite {
            form.value = environment.value.clone();
        } else {
            match parse_conn_url(&environment.value) {
                Some((parsed_engine, parts)) if parsed_engine == engine => form.parts = parts,
                _ => {
                    form.raw = true;
                    form.value = environment.value.clone();
                }
            }
        }
        form
    }

    pub fn title(&self) -> String {
        match &self.mode {
            SqlFormMode::NewConnection => String::from(" Nueva conexion "),
            SqlFormMode::NewEnvironment {
                connection_name, ..
            } => format!(
                " Nuevo entorno · {connection_name} [{}] ",
                self.engine.as_str()
            ),
            SqlFormMode::EditEnvironment {
                connection_name,
                env_name,
                ..
            } => format!(
                " Editar {connection_name} · {env_name} [{}] ",
                self.engine.as_str()
            ),
        }
    }

    /// The rows shown, in order. Depends on the mode and the engine, so the
    /// focus is always an index into this list rather than a fixed field.
    pub fn fields(&self) -> Vec<SqlFormField> {
        let mut fields = Vec::new();
        match self.mode {
            SqlFormMode::NewConnection => {
                fields.push(SqlFormField::Name);
                fields.push(SqlFormField::Engine);
            }
            SqlFormMode::NewEnvironment { .. } => fields.push(SqlFormField::Name),
            SqlFormMode::EditEnvironment { .. } => {}
        }
        if self.engine == Engine::Sqlite || self.raw {
            fields.push(SqlFormField::Value);
        } else {
            fields.extend([
                SqlFormField::Host,
                SqlFormField::Port,
                SqlFormField::User,
                SqlFormField::Password,
                SqlFormField::Database,
            ]);
            if self.engine == Engine::Postgres {
                fields.push(SqlFormField::Tls);
            }
            fields.push(SqlFormField::VerifyCert);
        }
        if self.engine != Engine::Sqlite {
            fields.push(SqlFormField::Secret);
        }
        fields.push(SqlFormField::ReadOnly);
        fields
    }

    pub fn focused(&self) -> SqlFormField {
        let fields = self.fields();
        fields[self.focus.min(fields.len() - 1)]
    }

    pub fn move_focus(&mut self, delta: i32) {
        self.absorb_pasted_url();
        let len = self.fields().len() as i32;
        self.focus = (self.focus as i32 + delta).rem_euclid(len) as usize;
    }

    pub fn is_choice(field: SqlFormField) -> bool {
        matches!(
            field,
            SqlFormField::Engine
                | SqlFormField::Tls
                | SqlFormField::VerifyCert
                | SqlFormField::Secret
                | SqlFormField::ReadOnly
        )
    }

    pub fn label(&self, field: SqlFormField) -> &'static str {
        match field {
            SqlFormField::Name => match self.mode {
                SqlFormMode::NewEnvironment { .. } => "Entorno",
                _ => "Nombre",
            },
            SqlFormField::Engine => "Motor",
            SqlFormField::Value => {
                if self.engine == Engine::Sqlite {
                    "Archivo"
                } else {
                    "Conexion"
                }
            }
            SqlFormField::Host => "Host",
            SqlFormField::Port => "Puerto",
            SqlFormField::User => "Usuario",
            SqlFormField::Password => "Clave",
            SqlFormField::Database => "Base",
            SqlFormField::Tls => "TLS",
            SqlFormField::VerifyCert => "Certificado",
            SqlFormField::Secret => "Secreto",
            SqlFormField::ReadOnly => "Solo lectura",
        }
    }

    /// The text shown for a row. The password is masked unless revealed.
    pub fn display(&self, field: SqlFormField) -> String {
        match field {
            SqlFormField::Name => self.name.clone(),
            SqlFormField::Engine => self.engine.as_str().to_string(),
            SqlFormField::Value => self.value.clone(),
            SqlFormField::Host => self.parts.host.clone(),
            SqlFormField::Port => self.parts.port.clone(),
            SqlFormField::User => self.parts.user.clone(),
            SqlFormField::Password => {
                if self.reveal_password {
                    self.parts.password.clone()
                } else {
                    "•".repeat(self.parts.password.chars().count())
                }
            }
            SqlFormField::Database => self.parts.database.clone(),
            SqlFormField::Tls => self.parts.tls.label().to_string(),
            SqlFormField::VerifyCert => String::from(if self.parts.verify_cert {
                "validar"
            } else {
                "no validar (autofirmado o CA interna)"
            }),
            SqlFormField::Secret => String::from(if self.secret {
                "si (el valor se guarda en .env)"
            } else {
                "no (queda en connection.toml)"
            }),
            SqlFormField::ReadOnly => String::from(if self.read_only {
                "si (la base rechaza los cambios)"
            } else {
                "no (se puede modificar)"
            }),
        }
    }

    /// Greyed-out hint shown while a text row is still empty.
    pub fn placeholder(&self, field: SqlFormField) -> &'static str {
        match field {
            SqlFormField::Value => self.engine.value_hint(),
            SqlFormField::Host => "host, o pega aca un connection string entero",
            SqlFormField::Database => "(opcional)",
            _ => "",
        }
    }

    fn text_mut(&mut self, field: SqlFormField) -> Option<&mut String> {
        match field {
            SqlFormField::Name => Some(&mut self.name),
            SqlFormField::Value => Some(&mut self.value),
            SqlFormField::Host => Some(&mut self.parts.host),
            SqlFormField::Port => Some(&mut self.parts.port),
            SqlFormField::User => Some(&mut self.parts.user),
            SqlFormField::Password => Some(&mut self.parts.password),
            SqlFormField::Database => Some(&mut self.parts.database),
            SqlFormField::Engine
            | SqlFormField::Tls
            | SqlFormField::VerifyCert
            | SqlFormField::Secret
            | SqlFormField::ReadOnly => None,
        }
    }

    /// Any edit makes a previous test result or error stale.
    fn touched(&mut self) {
        if !matches!(self.test, Some(SqlFormTest::Running(_))) {
            self.test = None;
        }
        self.error = None;
    }

    pub fn type_char(&mut self, c: char) {
        let field = self.focused();
        if Self::is_choice(field) {
            if c == ' ' {
                self.cycle(1);
            }
            return;
        }
        if field == SqlFormField::Port && !c.is_ascii_digit() {
            return;
        }
        if let Some(text) = self.text_mut(field) {
            text.push(c);
        }
        self.touched();
    }

    pub fn backspace(&mut self) {
        let field = self.focused();
        if let Some(text) = self.text_mut(field) {
            text.pop();
        }
        self.touched();
    }

    /// Left/Right on a choice row. A no-op on a text row.
    pub fn cycle(&mut self, delta: i32) {
        match self.focused() {
            SqlFormField::Engine => {
                let current = ENGINES
                    .iter()
                    .position(|engine| *engine == self.engine)
                    .unwrap_or(0) as i32;
                let next = (current + delta).rem_euclid(ENGINES.len() as i32) as usize;
                self.set_engine(ENGINES[next]);
            }
            SqlFormField::Tls => {
                let current = TlsMode::ALL
                    .iter()
                    .position(|mode| *mode == self.parts.tls)
                    .unwrap_or(0) as i32;
                let next = (current + delta).rem_euclid(TlsMode::ALL.len() as i32) as usize;
                self.parts.tls = TlsMode::ALL[next];
            }
            SqlFormField::VerifyCert => self.parts.verify_cert = !self.parts.verify_cert,
            SqlFormField::Secret => self.secret = !self.secret,
            SqlFormField::ReadOnly => self.read_only = !self.read_only,
            _ => return,
        }
        self.touched();
    }

    fn set_engine(&mut self, engine: Engine) {
        let previous = self.engine;
        if previous == engine {
            return;
        }
        // Follow the engine's default port unless the user typed their own.
        if self.parts.port.is_empty() || self.parts.port == default_port(previous) {
            self.parts.port = default_port(engine).to_string();
        }
        if engine != Engine::Postgres {
            self.parts.tls = TlsMode::Auto;
        }
        self.secret = engine != Engine::Sqlite;
        self.engine = engine;
    }

    /// If a whole connection string was pasted into Host, spreads it over
    /// the fields. When creating a connection it also switches the engine
    /// to the URL's; otherwise a URL for another engine is left alone and
    /// reported when the form is validated.
    pub fn absorb_pasted_url(&mut self) -> bool {
        if self.raw || self.engine == Engine::Sqlite || !self.parts.host.contains("://") {
            return false;
        }
        let Some((engine, mut parts)) = parse_conn_url(&self.parts.host) else {
            return false;
        };
        if engine != self.engine {
            if self.mode != SqlFormMode::NewConnection {
                return false;
            }
            self.engine = engine;
        }
        if parts.port.is_empty() {
            parts.port = default_port(engine).to_string();
        }
        self.parts = parts;
        self.touched();
        true
    }

    /// Validates the fields and returns the single string an environment
    /// stores: the sqlite path, or the built (or verbatim) connection URL.
    pub fn connection_value(&mut self) -> Result<String, String> {
        self.absorb_pasted_url();
        if self.engine == Engine::Sqlite {
            let path = self.value.trim();
            if path.is_empty() {
                return Err(String::from("Hace falta la ruta del archivo"));
            }
            return Ok(expand_home(path));
        }
        if self.raw {
            let value = self.value.trim();
            if value.is_empty() {
                return Err(String::from("Hace falta el connection string"));
            }
            return Ok(value.to_string());
        }
        let host = self.parts.host.trim();
        if host.is_empty() {
            return Err(String::from("Hace falta el host"));
        }
        if host.contains("://") {
            return Err(format!(
                "Ese connection string no es de {}",
                self.engine.as_str()
            ));
        }
        Ok(build_conn_url(self.engine, &self.parts))
    }
}

/// `~/datos/app.sqlite` → the absolute path. Sqlite itself does not expand
/// `~`, and it is the first thing anyone types for a local file.
fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg_form() -> SqlConnForm {
        SqlConnForm::new_connection()
    }

    #[test]
    fn parses_a_full_postgres_url() {
        let (engine, parts) =
            parse_conn_url("postgres://ana:s3creta@db.interna:6543/ventas?sslmode=require")
                .unwrap();
        assert_eq!(engine, Engine::Postgres);
        assert_eq!(parts.host, "db.interna");
        assert_eq!(parts.port, "6543");
        assert_eq!(parts.user, "ana");
        assert_eq!(parts.password, "s3creta");
        assert_eq!(parts.database, "ventas");
        assert_eq!(parts.tls, TlsMode::Require);
        assert!(parts.verify_cert);
        assert_eq!(parts.extra_params, "");
    }

    #[test]
    fn parses_a_minimal_url_and_rejects_other_text() {
        let (engine, parts) = parse_conn_url("mysql://localhost").unwrap();
        assert_eq!(engine, Engine::Mysql);
        assert_eq!(parts.host, "localhost");
        assert_eq!(parts.port, "");
        assert_eq!(parts.user, "");
        assert_eq!(parts.database, "");

        assert!(parse_conn_url("host=localhost user=ana").is_none());
        assert!(parse_conn_url("sqlite:///tmp/x.sqlite").is_none());
        assert!(parse_conn_url("postgres://host:puerto/base").is_none());
    }

    #[test]
    fn a_password_with_reserved_characters_survives_build_and_parse() {
        let parts = ConnParts {
            host: String::from("localhost"),
            port: String::from("5432"),
            user: String::from("ana@empresa"),
            password: String::from("p@ss:w/rd #1 ñ%"),
            database: String::from("mi base"),
            ..ConnParts::default()
        };
        let url = build_conn_url(Engine::Postgres, &parts);
        assert!(!url.contains("p@ss"));
        let (_, parsed) = parse_conn_url(&url).unwrap();
        assert_eq!(parsed, parts);
    }

    #[test]
    fn an_unescaped_at_sign_in_a_handwritten_password_still_parses() {
        let (_, parts) = parse_conn_url("postgres://ana:cl@ve@host:5432/base").unwrap();
        assert_eq!(parts.user, "ana");
        assert_eq!(parts.password, "cl@ve");
        assert_eq!(parts.host, "host");
    }

    #[test]
    fn tls_fields_round_trip_and_unknown_params_are_kept() {
        let url = "postgres://u:p@h:5432/b?application_name=mdnav&sslmode=require&sslinsecure=true";
        let (engine, parts) = parse_conn_url(url).unwrap();
        assert_eq!(parts.tls, TlsMode::Require);
        assert!(!parts.verify_cert);
        assert_eq!(parts.extra_params, "application_name=mdnav");
        assert_eq!(build_conn_url(engine, &parts), url);

        // An sslmode the form has no option for is left untouched.
        let (_, parts) = parse_conn_url("postgres://h/b?sslmode=verify-full").unwrap();
        assert_eq!(parts.tls, TlsMode::Auto);
        assert_eq!(parts.extra_params, "sslmode=verify-full");
    }

    #[test]
    fn build_omits_what_is_empty() {
        let parts = ConnParts {
            host: String::from("localhost"),
            ..ConnParts::default()
        };
        assert_eq!(build_conn_url(Engine::Mysql, &parts), "mysql://localhost");

        let parts = ConnParts {
            host: String::from("localhost"),
            verify_cert: false,
            ..ConnParts::default()
        };
        assert_eq!(
            build_conn_url(Engine::Mysql, &parts),
            "mysql://localhost/?sslinsecure=true"
        );
    }

    #[test]
    fn ipv6_hosts_are_bracketed() {
        let (_, parts) = parse_conn_url("postgres://u@[::1]:5432/b").unwrap();
        assert_eq!(parts.host, "::1");
        assert_eq!(parts.port, "5432");
        assert_eq!(
            build_conn_url(Engine::Postgres, &parts),
            "postgres://u@[::1]:5432/b"
        );
    }

    #[test]
    fn fields_follow_the_engine_and_the_mode() {
        let mut form = pg_form();
        assert_eq!(
            form.fields(),
            vec![
                SqlFormField::Name,
                SqlFormField::Engine,
                SqlFormField::Host,
                SqlFormField::Port,
                SqlFormField::User,
                SqlFormField::Password,
                SqlFormField::Database,
                SqlFormField::Tls,
                SqlFormField::VerifyCert,
                SqlFormField::Secret,
                SqlFormField::ReadOnly,
            ]
        );

        form.focus = 1;
        form.cycle(1);
        assert_eq!(form.engine, Engine::Mysql);
        assert_eq!(form.parts.port, "3306");
        assert!(!form.fields().contains(&SqlFormField::Tls));

        form.cycle(1);
        assert_eq!(form.engine, Engine::Sqlite);
        assert!(!form.secret);
        assert_eq!(
            form.fields(),
            vec![
                SqlFormField::Name,
                SqlFormField::Engine,
                SqlFormField::Value,
                SqlFormField::ReadOnly
            ]
        );
    }

    #[test]
    fn a_custom_port_is_not_replaced_when_the_engine_changes() {
        let mut form = pg_form();
        form.parts.port = String::from("6000");
        form.focus = 1;
        form.cycle(1);
        assert_eq!(form.parts.port, "6000");
    }

    #[test]
    fn pasting_a_url_into_host_fills_the_form_and_switches_engine() {
        let mut form = pg_form();
        form.parts.host = String::from("mysql://ana:clave@db:3307/ventas");
        assert!(form.absorb_pasted_url());
        assert_eq!(form.engine, Engine::Mysql);
        assert_eq!(form.parts.host, "db");
        assert_eq!(form.parts.port, "3307");
        assert_eq!(form.parts.password, "clave");
        assert_eq!(
            form.connection_value().unwrap(),
            "mysql://ana:clave@db:3307/ventas"
        );
    }

    #[test]
    fn a_url_for_another_engine_is_rejected_outside_a_new_connection() {
        let mut form = SqlConnForm::new_environment(
            PathBuf::from("/tmp/x"),
            String::from("x"),
            Engine::Postgres,
        );
        form.parts.host = String::from("mysql://db/ventas");
        assert!(!form.absorb_pasted_url());
        assert!(form.connection_value().is_err());
    }

    #[test]
    fn typing_validates_the_port_and_masks_the_password() {
        let mut form = pg_form();
        form.focus = 3;
        assert_eq!(form.focused(), SqlFormField::Port);
        form.backspace();
        form.type_char('x');
        form.type_char('7');
        assert_eq!(form.parts.port, "5437");

        form.focus = 5;
        for c in "abc".chars() {
            form.type_char(c);
        }
        assert_eq!(form.display(SqlFormField::Password), "•••");
        form.reveal_password = true;
        assert_eq!(form.display(SqlFormField::Password), "abc");
    }

    #[test]
    fn connection_value_requires_a_host_or_a_path() {
        let mut form = pg_form();
        form.parts.host.clear();
        assert!(form.connection_value().is_err());

        form.focus = 1;
        form.cycle(-1);
        assert_eq!(form.engine, Engine::Sqlite);
        assert!(form.connection_value().is_err());
        form.value = String::from("/tmp/base.sqlite");
        assert_eq!(form.connection_value().unwrap(), "/tmp/base.sqlite");
    }

    #[test]
    fn editing_splits_a_url_and_keeps_an_unparseable_value_verbatim() {
        let environment = SqlEnvironmentEntry {
            name: String::from("prod"),
            secret: true,
            read_only: true,
            value: String::from("postgres://ana:clave@db:5432/ventas"),
        };
        let mut form = SqlConnForm::edit_environment(
            PathBuf::from("/tmp/x"),
            String::from("x"),
            Engine::Postgres,
            &environment,
        );
        assert!(!form.raw);
        assert!(form.secret);
        assert_eq!(form.parts.user, "ana");
        assert_eq!(form.fields()[0], SqlFormField::Host);
        assert_eq!(form.connection_value().unwrap(), environment.value);

        let dsn = SqlEnvironmentEntry {
            name: String::from("dev"),
            secret: false,
            read_only: false,
            value: String::from("host=localhost user=ana dbname=ventas"),
        };
        let mut form = SqlConnForm::edit_environment(
            PathBuf::from("/tmp/x"),
            String::from("x"),
            Engine::Postgres,
            &dsn,
        );
        assert!(form.raw);
        assert_eq!(
            form.fields(),
            vec![
                SqlFormField::Value,
                SqlFormField::Secret,
                SqlFormField::ReadOnly
            ]
        );
        assert_eq!(form.connection_value().unwrap(), dsn.value);
    }
}
