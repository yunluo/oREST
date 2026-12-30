//! Configuration: one TOML file, one process, any number of databases.
//!
//! Layout — every database is a full `[db.<name>]` section served under
//! `/<name>/...`; there is no default database and sections never inherit:
//!
//! ```toml
//! [db.main]
//! uri = "oracle://api:secret@dbhost:1521/orclpdb"
//! schemas = ["API"]
//! anon-role = "anon"
//!
//! [db.legacy]
//! uri = "oracle://scott:tiger@oldhost:1521/LEGACY"
//! schemas = ["MES"]
//! pool = 5
//!
//! [server]
//! host = "127.0.0.1"
//! port = 3000
//!
//! [jwt]
//! secret = "..."
//!
//! [queries]
//! path = "./queries"
//! ```
//!
//! Environment variables (`PGRST_*` / `OREST_*`) override process-level groups
//! through an explicit mapping table and patch the first declared database;
//! the other named database sections are file-only, because their names would
//! not survive an environment variable.

use std::path::Path;

use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid configuration: {0}")]
    Invalid(String),
    #[error("cannot read configuration file {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
}

/// How database identifiers are matched and rendered in JSON. Parsed and
/// stored for compatibility; only `preserve` changes no behaviour yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IdentifierCase {
    /// Use the identifier spelling stored in the data dictionary (default).
    #[default]
    Preserve,
    /// Reserved: lowercase identifiers in JSON output are not applied yet.
    Lower,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OpenApiMode {
    #[default]
    FollowPrivileges,
    IgnorePrivileges,
    Disabled,
}

/// The `oracle://user:password@host:port/service` connection string, split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbUri {
    pub user: String,
    pub password: String,
    pub connect_string: String,
}

impl DbUri {
    pub fn parse(uri: &str) -> Result<Self, ConfigError> {
        let rest = uri
            .strip_prefix("oracle://")
            .or_else(|| uri.strip_prefix("oracle:"))
            .unwrap_or(uri);
        let (userinfo, connect_string) = match rest.rsplit_once('@') {
            Some((userinfo, rest)) => (userinfo, rest),
            None => {
                return Err(ConfigError::Invalid(format!(
                    "db uri must look like oracle://user:password@host:port/service, got '{uri}'"
                )));
            }
        };
        let (user, password) = match userinfo.split_once(':') {
            Some((user, password)) => (user, password),
            None => (userinfo, ""),
        };
        let user = percent_decode(user);
        if user.is_empty() {
            return Err(ConfigError::Invalid(
                "the db uri is missing the database user".into(),
            ));
        }
        Ok(Self {
            user,
            password: percent_decode(password),
            connect_string: connect_string.trim_end_matches('/').to_string(),
        })
    }
}

fn percent_decode(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

/// Every setting of one database. Built from [`RawDb`] (the TOML shape), so
/// the public fields stay plain values with the URI already split.
#[derive(Debug, Clone)]
pub struct DbConfig {
    pub uri: String,
    pub user: String,
    pub password: String,
    /// Oracle connect string, for example `dbhost:1521/orclpdb`.
    pub connect_string: String,
    pub pool_size: u32,
    pub pool_min: u32,
    /// Seconds to wait for a free pool slot before the request fails with
    /// PGRST003.
    pub pool_acquisition_timeout: u64,
    /// Seconds after which pool connections are recycled; 0 disables it.
    pub pool_max_lifetime: u64,
    /// Seconds of inactivity after which pool connections are recycled;
    /// 0 disables it.
    pub pool_max_idletime: u64,
    /// Exposed schemas; the first one is the default (`Accept-Profile`).
    pub schemas: Vec<String>,
    pub extra_search_path: Vec<String>,
    pub anon_role: Option<String>,
    /// Row cap for every read, `max-rows` in the file. Unset means the
    /// built-in default ([`DEFAULT_MAX_ROWS`]); an explicit `0` lifts the cap.
    pub max_rows: Option<u64>,
    /// HTTP methods this database must not serve (`disabled-methods`), stored
    /// uppercase. Disabling is fail-close: the method answers 405 before any
    /// session work, and it disappears from `Allow` and the OpenAPI document.
    pub disabled_methods: Vec<String>,
    pub pre_request: Option<String>,
    /// Driver call timeout in milliseconds, `statement-timeout` in the file.
    /// Unset means the built-in default ([`DEFAULT_STATEMENT_TIMEOUT_MS`]); an
    /// explicit `0` disables the timeout.
    pub statement_timeout_ms: Option<u64>,
    pub identifier_case: IdentifierCase,
    /// Publish the JWT claims to `SYS_CONTEXT('OREST', ...)` on every request.
    /// Requires `CREATE CONTEXT OREST USING ...` in the database, so it is off
    /// by default.
    pub jwt_context: bool,
}

/// Row cap applied to every read when the configuration does not say
/// otherwise. A default cap keeps an anonymous `GET` from pulling whole
/// tables into the response and the pool; `max-rows = 0` lifts it.
pub const DEFAULT_MAX_ROWS: u64 = 1000;

/// Driver call timeout in milliseconds applied when the configuration does
/// not say otherwise, so a runaway query cannot hold a pool slot forever;
/// `statement-timeout = 0` disables it.
pub const DEFAULT_STATEMENT_TIMEOUT_MS: u64 = 30_000;

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            uri: String::new(),
            user: "orest".to_string(),
            password: String::new(),
            connect_string: "localhost:1521/orclpdb".to_string(),
            pool_size: 10,
            pool_min: 1,
            pool_acquisition_timeout: 10,
            pool_max_lifetime: 1800,
            pool_max_idletime: 30,
            schemas: Vec::new(),
            extra_search_path: Vec::new(),
            anon_role: None,
            max_rows: Some(DEFAULT_MAX_ROWS),
            disabled_methods: Vec::new(),
            pre_request: None,
            statement_timeout_ms: Some(DEFAULT_STATEMENT_TIMEOUT_MS),
            identifier_case: IdentifierCase::Preserve,
            jwt_context: false,
        }
    }
}

/// Shared semantics for the two "explicit 0 lifts the limit" settings: absent
/// means the built-in default cap, `0` means unlimited, anything else is taken
/// verbatim.
fn normalize_limit(value: Option<u64>, default: u64) -> Option<u64> {
    match value {
        None => Some(default),
        Some(0) => None,
        Some(n) => Some(n),
    }
}

impl DbConfig {
    /// Whether a request method (uppercase, as `http::Method::as_str`) must be
    /// refused for this database. `HEAD` is folded into `GET` when the
    /// configuration is normalized, so disabling `GET` (or `HEAD`) disables
    /// both.
    pub fn disables_method(&self, method: &str) -> bool {
        let name = if method == "HEAD" { "GET" } else { method };
        self.disabled_methods
            .iter()
            .any(|disabled| disabled == name)
    }
}

/// The `[db]` table as it appears in the file, before the URI is split and
/// the defaults applied.
#[derive(Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
struct RawDb {
    uri: String,
    schemas: Vec<String>,
    extra_search_path: Vec<String>,
    anon_role: Option<String>,
    pool: Option<u32>,
    pool_min: Option<u32>,
    pool_acquisition_timeout: Option<u64>,
    pool_max_lifetime: Option<u64>,
    pool_max_idletime: Option<u64>,
    max_rows: Option<u64>,
    disabled_methods: Option<Vec<String>>,
    pre_request: Option<String>,
    /// `statement-timeout` in the file.
    #[serde(rename = "statement-timeout")]
    statement_timeout_ms: Option<u64>,
    identifier_case: Option<IdentifierCase>,
    jwt_context: Option<bool>,
}

impl Default for RawDb {
    fn default() -> Self {
        Self {
            uri: String::new(),
            schemas: Vec::new(),
            extra_search_path: Vec::new(),
            anon_role: None,
            pool: None,
            pool_min: None,
            pool_acquisition_timeout: None,
            pool_max_lifetime: None,
            pool_max_idletime: None,
            max_rows: None,
            disabled_methods: None,
            pre_request: None,
            statement_timeout_ms: None,
            identifier_case: None,
            jwt_context: None,
        }
    }
}

impl RawDb {
    /// Applies the defaults, the URI split and the pool sanity checks. Every
    /// database is configured in full: sections do not inherit from each
    /// other, so a value is either spelled out or the built-in default.
    fn finish(self, context: &str) -> Result<DbConfig, ConfigError> {
        let mut db = DbConfig::default();
        let parsed = DbUri::parse(&self.uri)
            .map_err(|error| ConfigError::Invalid(format!("{context}: {error}")))?;
        db.uri = self.uri;
        db.user = parsed.user;
        db.password = parsed.password;
        db.connect_string = parsed.connect_string;

        if !self.schemas.is_empty() {
            db.schemas = self.schemas;
        }
        if db.schemas.is_empty() {
            db.schemas = vec![db.user.to_ascii_uppercase()];
        }
        if !self.extra_search_path.is_empty() {
            db.extra_search_path = self.extra_search_path;
        }
        db.anon_role = self.anon_role;
        if let Some(pool) = self.pool {
            db.pool_size = pool;
        }
        if let Some(min) = self.pool_min {
            db.pool_min = min;
        }
        if let Some(timeout) = self.pool_acquisition_timeout {
            db.pool_acquisition_timeout = timeout;
        }
        if let Some(lifetime) = self.pool_max_lifetime {
            db.pool_max_lifetime = lifetime;
        }
        if let Some(idletime) = self.pool_max_idletime {
            db.pool_max_idletime = idletime;
        }
        db.max_rows = normalize_limit(self.max_rows, DEFAULT_MAX_ROWS);
        if let Some(methods) = self.disabled_methods {
            db.disabled_methods = normalize_methods(&methods)
                .map_err(|error| ConfigError::Invalid(format!("{context}: {error}")))?;
        }
        db.pre_request = self.pre_request;
        if let Some(pre_request) = &db.pre_request
            && !crate::db::session::is_valid_procedure_name(pre_request)
        {
            return Err(ConfigError::Invalid(format!(
                "{context}: pre-request must be a PL/SQL procedure name like API.PRE_REQUEST"
            )));
        }
        db.statement_timeout_ms =
            normalize_limit(self.statement_timeout_ms, DEFAULT_STATEMENT_TIMEOUT_MS);
        if let Some(identifier_case) = self.identifier_case {
            db.identifier_case = identifier_case;
        }
        if let Some(jwt_context) = self.jwt_context {
            db.jwt_context = jwt_context;
        }
        if db.pool_size == 0 {
            return Err(ConfigError::Invalid(format!(
                "{context}: pool must be at least 1"
            )));
        }
        if db.pool_min > db.pool_size {
            return Err(ConfigError::Invalid(format!(
                "{context}: pool-min cannot be greater than pool"
            )));
        }
        Ok(db)
    }
}

/// Validates and normalizes the `disabled-methods` entries: uppercase, with
/// `HEAD` folded into `GET` (same read without a body). `OPTIONS` is rejected
/// because it is never a data path: it answers CORS preflights and advertises
/// `Allow`, so disabling it would only break well-behaved clients.
fn normalize_methods(methods: &[String]) -> Result<Vec<String>, String> {
    let mut normalized = Vec::with_capacity(methods.len());
    for method in methods {
        let raw = method.trim().to_ascii_uppercase();
        if raw.is_empty() {
            return Err("disabled-methods contains an empty entry".to_string());
        }
        if raw == "OPTIONS" {
            return Err(
                "OPTIONS cannot be disabled: it only serves CORS preflights and Allow".to_string(),
            );
        }
        if !matches!(
            raw.as_str(),
            "GET" | "HEAD" | "POST" | "PATCH" | "PUT" | "DELETE"
        ) {
            return Err(format!("unknown method in disabled-methods: '{method}'"));
        }
        let name: String = if raw == "HEAD" {
            "GET".to_string()
        } else {
            raw
        };
        if !normalized.contains(&name) {
            normalized.push(name);
        }
    }
    Ok(normalized)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub cors_allowed_origins: Vec<String>,
    pub openapi_mode: OpenApiMode,
    /// `reload-token`: shared secret required by `POST /_reload`. When it is
    /// absent the endpoint does not exist (404), so a reload can never be
    /// triggered by an unauthenticated caller.
    pub reload_token: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 3000,
            cors_allowed_origins: Vec::new(),
            openapi_mode: OpenApiMode::FollowPrivileges,
            reload_token: None,
        }
    }
}

/// Custom query scripts (`/_QUERIES/{location}/{name}`), served by the
/// default database.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct QueriesConfig {
    /// Directory that holds `<location>/<name>.read.sql`. Disabled when unset.
    pub path: Option<String>,
    /// Default-deny access control for scripts. Needs a JWT secret; without
    /// one the whole feature is disabled (fail close).
    pub restrict: bool,
    pub scripts: Vec<ScriptRule>,
}

/// One `scripts` entry: `"location/name"`, with `*` matching anything.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ScriptRule {
    pub location: String,
    pub name: String,
}

impl TryFrom<String> for ScriptRule {
    type Error = ConfigError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let entry = value.trim();
        let Some((location, name)) = entry.split_once('/') else {
            return Err(ConfigError::Invalid(format!(
                "script entries must look like location/name, got '{entry}'"
            )));
        };
        if !is_script_rule_part(location) || !is_script_rule_part(name) {
            return Err(ConfigError::Invalid(format!(
                "invalid script entry '{entry}'"
            )));
        }
        Ok(Self {
            location: location.to_string(),
            name: name.to_string(),
        })
    }
}

/// The character set matches the URL segments the scripts are addressed by,
/// so a rule can never silently fail to match.
fn is_script_rule_part(value: &str) -> bool {
    value == "*"
        || (!value.is_empty()
            && value.len() <= 128
            && value != "."
            && value != ".."
            && value
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')))
}

/// JWT handling, the `[jwt]` group.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct AuthConfig {
    #[serde(rename = "secret")]
    pub jwt_secret: Option<String>,
    #[serde(rename = "aud")]
    pub jwt_aud: Option<String>,
    /// Claim holding the database role, `role` by default.
    #[serde(rename = "role-claim-key")]
    pub role_claim_key: String,
    /// Whether `?access_token=` in the URL may authenticate
    /// (`allow-query-token`). Off by default: a token in the URL leaks
    /// through browser history, proxy logs and the `Referer` header, so the
    /// `Authorization: Bearer` header is the supported way. When off, a
    /// request that carries `?access_token=` is rejected outright.
    #[serde(rename = "allow-query-token")]
    pub allow_query_token: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            jwt_secret: None,
            jwt_aud: None,
            role_claim_key: "role".to_string(),
            allow_query_token: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NamedDbConfig {
    /// Lowercase URL prefix; matched case-insensitively in requests.
    pub name: String,
    pub db: DbConfig,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    /// Every database of the process, in configuration order. There is no
    /// default one: all of them are served under their `/{name}/...` prefix.
    pub databases: Vec<NamedDbConfig>,
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub queries: QueriesConfig,
    pub log_level: String,
    pub verbose_errors: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            databases: Vec::new(),
            server: ServerConfig::default(),
            auth: AuthConfig::default(),
            queries: QueriesConfig::default(),
            log_level: "info".to_string(),
            verbose_errors: true,
        }
    }
}

impl AppConfig {
    /// Reads the configuration file (when given) and applies the environment
    /// overrides on top.
    pub fn load(config_path: Option<&Path>) -> Result<Self, ConfigError> {
        let mut table = match config_path {
            Some(path) => read_config_file(path)?,
            None => toml::Table::new(),
        };
        apply_env(&mut table);
        Self::from_table(table)
    }

    /// Parses configuration text directly (tests and embedded setups).
    pub fn from_toml(content: &str) -> Result<Self, ConfigError> {
        let table: toml::Table = toml::from_str(content.trim_start_matches('\u{feff}'))
            .map_err(|error| ConfigError::Invalid(format!("invalid TOML: {error}")))?;
        Self::from_table(table)
    }

    fn from_table(table: toml::Table) -> Result<Self, ConfigError> {
        let mut config = Self::build(table)?;
        apply_db_env(&mut config)?;
        Ok(config)
    }

    /// The environment-free part of [`Self::from_table`]: parsing and
    /// validating the TOML shape. Tests use it to inject environment
    /// variables instead of racing `std::env::set_var` with parallel tests.
    fn build(mut table: toml::Table) -> Result<Self, ConfigError> {
        let db_table = take_table(&mut table, "db")?;

        // Every `[db.<name>]` section is one database, configured in full.
        // There is no default database and no inheritance between sections.
        // The sections keep their file order.
        let mut databases = Vec::new();
        for (name, section) in db_table {
            if !section.is_table() {
                return Err(ConfigError::Invalid(
                    "the [db] group only holds named databases: write [db.<name>] sections".into(),
                ));
            }
            if !is_db_name(&name) {
                return Err(ConfigError::Invalid(format!(
                    "[db.{name}] is not a valid database name: use ASCII letters, digits, '_' or '-', up to 128 characters"
                )));
            }
            let lowered = name.to_ascii_lowercase();
            if matches!(lowered.as_str(), "rpc" | "_reload" | "_queries") {
                return Err(ConfigError::Invalid(format!(
                    "[db.{name}] collides with a fixed route; pick another name"
                )));
            }
            if databases
                .iter()
                .any(|named: &NamedDbConfig| named.name == lowered)
            {
                return Err(ConfigError::Invalid(format!(
                    "[db.{name}] differs from another database only in case"
                )));
            }
            let raw: RawDb = deserialize(section)
                .map_err(|error| ConfigError::Invalid(format!("[db.{name}]: {error}")))?;
            let db = raw.finish(&format!("db.{name}"))?;
            databases.push(NamedDbConfig { name: lowered, db });
        }

        let server: ServerConfig = group(&mut table, "server")?;
        let auth: AuthConfig = group(&mut table, "jwt")?;
        let queries: QueriesConfig = group(&mut table, "queries")?;
        let log_level = take_string(&mut table, "log-level").unwrap_or_else(|| "info".to_string());
        let verbose_errors = take_bool(&mut table, "verbose-errors").unwrap_or(true);

        if !table.is_empty() {
            let mut unknown: Vec<String> = table.keys().cloned().collect();
            unknown.sort();
            return Err(ConfigError::Invalid(format!(
                "unknown configuration keys: {}; top-level keys are log-level and verbose-errors, everything else belongs to a [db.<name>]/[server]/[jwt]/[queries] group",
                unknown.join(", ")
            )));
        }

        Ok(Self {
            databases,
            server,
            auth,
            queries,
            log_level,
            verbose_errors,
        })
    }
}

/// Which kind of value an environment override carries: parsing it here keeps
/// a numeric secret like `12345678...` a string instead of a number.
#[derive(Clone, Copy)]
enum EnvKind {
    Text,
    Number,
    Bool,
    /// Comma-separated list, mapped to a TOML array of strings.
    List,
}

/// The environment variables that override process-level groups, mapped to
/// their configuration paths.
const ENV_OVERRIDES: &[(&str, &str, EnvKind)] = &[
    ("jwt-secret", "jwt.secret", EnvKind::Text),
    ("jwt-aud", "jwt.aud", EnvKind::Text),
    ("jwt-role-claim-key", "jwt.role-claim-key", EnvKind::Text),
    (
        "jwt-allow-query-token",
        "jwt.allow-query-token",
        EnvKind::Bool,
    ),
    ("server-host", "server.host", EnvKind::Text),
    ("server-port", "server.port", EnvKind::Number),
    (
        "server-cors-allowed-origins",
        "server.cors-allowed-origins",
        EnvKind::List,
    ),
    ("server-reload-token", "server.reload-token", EnvKind::Text),
    ("openapi-mode", "server.openapi-mode", EnvKind::Text),
    ("queries-path", "queries.path", EnvKind::Text),
    ("queries-restrict", "queries.restrict", EnvKind::Bool),
    ("queries-scripts", "queries.scripts", EnvKind::List),
    ("log-level", "log-level", EnvKind::Text),
    ("db-verbose-errors", "verbose-errors", EnvKind::Bool),
];

/// The environment variables that patch the first declared database. With no
/// file at all (a pure-environment deployment) they create one named `main`.
const ENV_DB_OVERRIDES: &[(&str, EnvKind)] = &[
    ("db-uri", EnvKind::Text),
    ("db-schemas", EnvKind::Text),
    ("db-anon-role", EnvKind::Text),
    ("db-pool", EnvKind::Number),
    ("db-pool-min", EnvKind::Number),
    ("db-pool-acquisition-timeout", EnvKind::Number),
    ("db-pool-timeout", EnvKind::Number),
    ("db-pool-max-lifetime", EnvKind::Number),
    ("db-pool-max-idletime", EnvKind::Number),
    ("db-max-rows", EnvKind::Number),
    ("db-disabled-methods", EnvKind::Text),
    ("db-pre-request", EnvKind::Text),
    ("db-statement-timeout", EnvKind::Number),
    ("db-identifier-case", EnvKind::Text),
    ("db-jwt-context", EnvKind::Bool),
];

/// Applies the database environment overrides to the first declared database
/// (`databases[0]`), creating one named `main` when the configuration does not
/// declare any — that is how a pure-environment deployment defines its single
/// database. Containers usually hand the connection in through the
/// environment, so the secret never sits in a file.
fn apply_db_env(config: &mut AppConfig) -> Result<(), ConfigError> {
    apply_db_env_from(std::env::vars(), config)
}

/// The testable core of [`apply_db_env`]: the process environment is read only
/// in the thin wrapper, so tests inject their variables instead of racing
/// `std::env::set_var` with parallel tests.
fn apply_db_env_from(
    vars: impl Iterator<Item = (String, String)>,
    config: &mut AppConfig,
) -> Result<(), ConfigError> {
    let mut overrides: Vec<(&str, String)> = Vec::new();
    for (key, value) in vars {
        let Some(name) = key
            .strip_prefix("PGRST_")
            .or_else(|| key.strip_prefix("OREST_"))
        else {
            continue;
        };
        let normalized = normalize_key(name);
        let Some((suffix, _)) = ENV_DB_OVERRIDES
            .iter()
            .find(|(env_name, _)| *env_name == normalized)
        else {
            continue;
        };
        overrides.push((suffix, value));
    }
    if overrides.is_empty() {
        return Ok(());
    }
    if config.databases.is_empty() {
        config.databases.push(NamedDbConfig {
            name: "main".to_string(),
            db: DbConfig::default(),
        });
    }
    let db = &mut config.databases[0].db;
    let parse_number = |suffix: &str, value: &str| -> Result<u64, ConfigError> {
        value
            .trim()
            .parse::<u64>()
            .map_err(|_| ConfigError::Invalid(format!("{suffix} must be a number, got '{value}'")))
    };
    for (suffix, value) in overrides {
        match suffix {
            "db-uri" => {
                let parsed = DbUri::parse(&value)?;
                db.uri = value;
                db.user = parsed.user;
                db.password = parsed.password;
                db.connect_string = parsed.connect_string;
            }
            "db-schemas" => {
                let schemas: Vec<String> = value
                    .split(',')
                    .map(|part| part.trim().to_string())
                    .filter(|part| !part.is_empty())
                    .collect();
                if !schemas.is_empty() {
                    db.schemas = schemas;
                }
            }
            "db-anon-role" => db.anon_role = Some(value),
            "db-pool" => db.pool_size = parse_number(suffix, &value)? as u32,
            "db-pool-min" => db.pool_min = parse_number(suffix, &value)? as u32,
            "db-pool-acquisition-timeout" | "db-pool-timeout" => {
                db.pool_acquisition_timeout = parse_number(suffix, &value)?
            }
            "db-pool-max-lifetime" => db.pool_max_lifetime = parse_number(suffix, &value)?,
            "db-pool-max-idletime" => db.pool_max_idletime = parse_number(suffix, &value)?,
            "db-max-rows" => {
                db.max_rows = normalize_limit(Some(parse_number(suffix, &value)?), DEFAULT_MAX_ROWS)
            }
            "db-disabled-methods" => {
                let methods: Vec<String> = value
                    .split(',')
                    .map(|part| part.to_string())
                    .filter(|part| !part.trim().is_empty())
                    .collect();
                db.disabled_methods = normalize_methods(&methods)
                    .map_err(|error| ConfigError::Invalid(format!("{suffix}: {error}")))?;
            }
            "db-pre-request" => {
                if !crate::db::session::is_valid_procedure_name(&value) {
                    return Err(ConfigError::Invalid(format!(
                        "{suffix}: pre-request must be a PL/SQL procedure name like API.PRE_REQUEST"
                    )));
                }
                db.pre_request = Some(value);
            }
            "db-statement-timeout" => {
                db.statement_timeout_ms = normalize_limit(
                    Some(parse_number(suffix, &value)?),
                    DEFAULT_STATEMENT_TIMEOUT_MS,
                );
            }
            "db-identifier-case" => {
                db.identifier_case = IdentifierCase::deserialize(toml::Value::String(value))
                    .map_err(|error| ConfigError::Invalid(format!("{suffix}: {error}")))?;
            }
            "db-jwt-context" => db.jwt_context = value != "false",
            _ => {}
        }
    }
    if db.pool_size == 0 || db.pool_min > db.pool_size {
        return Err(ConfigError::Invalid(
            "db-pool / db-pool-min: pool must be at least 1 and pool-min cannot exceed pool".into(),
        ));
    }
    // A pure-environment deployment creates the database from defaults, so
    // `schemas` has to get the same fallback the file path applies
    // (`[user.to_uppercase()]`) instead of staying empty.
    if db.schemas.is_empty() && !db.user.is_empty() {
        db.schemas = vec![db.user.to_ascii_uppercase()];
    }
    Ok(())
}

fn take_table(table: &mut toml::Table, key: &str) -> Result<toml::Table, ConfigError> {
    match table.remove(key) {
        Some(toml::Value::Table(section)) => Ok(section),
        Some(_) => Err(ConfigError::Invalid(format!("[{key}] must be a table"))),
        None => Ok(toml::Table::new()),
    }
}

fn group<T: serde::de::DeserializeOwned + Default>(
    table: &mut toml::Table,
    key: &str,
) -> Result<T, ConfigError> {
    match table.remove(key) {
        Some(value) => {
            deserialize(value).map_err(|error| ConfigError::Invalid(format!("[{key}]: {error}")))
        }
        None => Ok(T::default()),
    }
}

/// `toml::from_value` by another name: a `toml::Value` is itself a serde
/// `Deserializer`, so any `Deserialize` type can be built straight from it.
fn deserialize<T: serde::de::DeserializeOwned>(value: toml::Value) -> Result<T, String> {
    T::deserialize(value).map_err(|error| error.to_string())
}

fn take_string(table: &mut toml::Table, key: &str) -> Option<String> {
    match table.remove(key)? {
        toml::Value::String(text) => Some(text),
        _ => None,
    }
}

fn take_bool(table: &mut toml::Table, key: &str) -> Option<bool> {
    match table.remove(key)? {
        toml::Value::Boolean(flag) => Some(flag),
        _ => None,
    }
}

/// URL prefix characters of a named database. Deliberately narrower than the
/// script segments: a name is also a file section title, so no dots.
fn is_db_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn read_config_file(path: &Path) -> Result<toml::Table, ConfigError> {
    let content = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.display().to_string(),
        source,
    })?;
    // Windows editors happily write a UTF-8 BOM.
    toml::from_str(content.trim_start_matches('\u{feff}')).map_err(|error| {
        ConfigError::Invalid(format!("{} is not valid TOML: {error}", path.display()))
    })
}

fn normalize_key(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

/// Applies the environment overrides on the table, before parsing.
fn apply_env(table: &mut toml::Table) {
    apply_env_from(std::env::vars(), table);
}

/// The testable core of [`apply_env`]: see [`apply_db_env_from`].
fn apply_env_from(vars: impl Iterator<Item = (String, String)>, table: &mut toml::Table) {
    for (key, value) in vars {
        let Some(name) = key
            .strip_prefix("PGRST_")
            .or_else(|| key.strip_prefix("OREST_"))
        else {
            continue;
        };
        let normalized = normalize_key(name);
        let Some((_, path, kind)) = ENV_OVERRIDES
            .iter()
            .find(|(env_name, _, _)| *env_name == normalized)
        else {
            continue;
        };
        set_path(table, path, env_value(&value, *kind));
    }
}

fn env_value(value: &str, kind: EnvKind) -> toml::Value {
    match kind {
        EnvKind::Text => toml::Value::String(value.to_string()),
        EnvKind::Bool => toml::Value::Boolean(value != "false"),
        EnvKind::Number => match value.trim().parse::<i64>() {
            Ok(number) => toml::Value::Integer(number),
            Err(_) => toml::Value::String(value.to_string()),
        },
        EnvKind::List => toml::Value::Array(
            value
                .split(',')
                .map(|part| toml::Value::String(part.trim().to_string()))
                .filter(|part| part.as_str().is_some_and(|text| !text.is_empty()))
                .collect(),
        ),
    }
}

fn set_path(table: &mut toml::Table, path: &str, value: toml::Value) {
    let (head, tail) = match path.split_once('.') {
        Some((head, tail)) => (head, Some(tail)),
        None => (path, None),
    };
    match tail {
        None => {
            table.insert(head.to_string(), value);
        }
        Some(tail) => {
            let entry = table
                .entry(head.to_string())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if let toml::Value::Table(section) = entry {
                set_path(section, tail, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_oracle_uri() {
        let parsed = DbUri::parse("oracle://api:secret@dbhost:1521/orclpdb").unwrap();
        assert_eq!(parsed.user, "api");
        assert_eq!(parsed.password, "secret");
        assert_eq!(parsed.connect_string, "dbhost:1521/orclpdb");
    }

    #[test]
    fn parses_percent_encoded_password() {
        let parsed = DbUri::parse("oracle://api:p%40ss%2Fword@dbhost:1521/orclpdb").unwrap();
        assert_eq!(parsed.password, "p@ss/word");
    }

    #[test]
    fn rejects_uri_without_host() {
        assert!(DbUri::parse("oracle://api:secret").is_err());
    }

    const MINIMAL: &str = "[db.main]\nuri = \"oracle://api:secret@dbhost:1521/orclpdb\"\n";

    #[test]
    fn defaults_schema_to_user() {
        let config = AppConfig::from_toml(MINIMAL).unwrap();
        assert_eq!(config.databases[0].db.schemas, vec!["API".to_string()]);
        assert_eq!(config.server.port, 3000);
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.log_level, "info");
        assert_eq!(config.databases.len(), 1);
    }

    #[test]
    fn applies_built_in_dos_defaults() {
        let config = AppConfig::from_toml(MINIMAL).unwrap();
        let db = &config.databases[0].db;
        // The safe defaults from the security review: a row cap and a driver
        // call timeout exist without any configuration.
        assert_eq!(db.max_rows, Some(DEFAULT_MAX_ROWS));
        assert_eq!(db.statement_timeout_ms, Some(DEFAULT_STATEMENT_TIMEOUT_MS));
        // The query-token switch defaults to off.
        assert!(!config.auth.allow_query_token);
    }

    #[test]
    fn zero_lifts_the_dos_defaults() {
        let config = AppConfig::from_toml(
            r#"
[db.main]
uri = "oracle://api:secret@dbhost:1521/orclpdb"
max-rows = 0
statement-timeout = 0
"#,
        )
        .unwrap();
        let db = &config.databases[0].db;
        assert_eq!(db.max_rows, None);
        assert_eq!(db.statement_timeout_ms, None);
    }

    #[test]
    fn reads_the_query_token_switch() {
        let config = AppConfig::from_toml(
            r#"
[jwt]
secret = "0123456789abcdef0123456789abcdef"
allow-query-token = true

[db.main]
uri = "oracle://api:secret@dbhost:1521/orclpdb"
"#,
        )
        .unwrap();
        assert!(config.auth.allow_query_token);
        let auth = crate::auth::JwtAuthenticator::from_config(&config.auth);
        assert!(auth.allows_query_token());
    }

    #[test]
    fn env_overrides_the_query_token_switch_and_dos_defaults() {
        let mut table = toml::from_str::<toml::Table>(MINIMAL).unwrap();
        let overrides: Vec<(String, String)> = vec![
            (
                "PGRST_JWT_ALLOW_QUERY_TOKEN".to_string(),
                "true".to_string(),
            ),
            ("PGRST_DB_MAX_ROWS".to_string(), "0".to_string()),
            ("PGRST_DB_STATEMENT_TIMEOUT".to_string(), "0".to_string()),
        ];
        apply_env_from(overrides.iter().cloned(), &mut table);
        let mut config = AppConfig::build(table).unwrap();
        apply_db_env_from(overrides.iter().cloned(), &mut config).unwrap();
        assert!(config.auth.allow_query_token);
        // `0` explicitly lifts the built-in caps.
        assert_eq!(config.databases[0].db.max_rows, None);
        assert_eq!(config.databases[0].db.statement_timeout_ms, None);
    }

    #[test]
    fn reads_toml_groups_and_typed_values() {
        let config = AppConfig::from_toml(
            r#"
log-level = "debug"
verbose-errors = true

[db.main]
uri = "oracle://api:secret@dbhost:1521/orclpdb"
schemas = ["API", "OTHER"]
anon-role = "anon"
max-rows = 1000
disabled-methods = ["delete", "PUT"]
jwt-context = true

[server]
port = 3100
openapi-mode = "ignore-privileges"
reload-token = "reload"

[jwt]
secret = "0123456789abcdef0123456789abcdef"
aud = "orest"

[queries]
path = "./queries"
restrict = true
scripts = ["reports/*", "ops/health"]
"#,
        )
        .unwrap();
        let main = &config.databases[0];
        assert_eq!(main.name, "main");
        assert_eq!(main.db.schemas, vec!["API", "OTHER"]);
        assert_eq!(main.db.anon_role.as_deref(), Some("anon"));
        assert_eq!(main.db.max_rows, Some(1000));
        assert_eq!(
            main.db.disabled_methods,
            vec!["DELETE".to_string(), "PUT".to_string()]
        );
        assert!(main.db.disables_method("DELETE"));
        assert!(!main.db.disables_method("HEAD"));
        assert!(!main.db.disables_method("POST"));
        assert!(main.db.jwt_context);
        assert_eq!(config.server.port, 3100);
        assert_eq!(config.server.openapi_mode, OpenApiMode::IgnorePrivileges);
        assert_eq!(config.server.reload_token.as_deref(), Some("reload"));
        assert_eq!(
            config.auth.jwt_secret.as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(config.auth.jwt_aud.as_deref(), Some("orest"));
        assert!(config.queries.restrict);
        assert_eq!(
            config.queries.scripts,
            vec![
                ScriptRule {
                    location: "reports".to_string(),
                    name: "*".to_string(),
                },
                ScriptRule {
                    location: "ops".to_string(),
                    name: "health".to_string(),
                },
            ]
        );
        assert_eq!(config.log_level, "debug");
        assert!(config.verbose_errors);
    }

    #[test]
    fn reads_named_databases_from_db_sub_tables() {
        let config = AppConfig::from_toml(
            r#"
[db.main]
uri = "oracle://api:secret@dbhost:1521/orclpdb"
schemas = ["API"]
anon-role = "anon"

[db.legacy]
uri = "oracle://scott:tiger@oldhost:1521/LEGACY"
schemas = ["MES"]
pool = 5

[db.Warehouse]
uri = "oracle://wh:pw@whost:1521/WH"
"#,
        )
        .unwrap();
        assert_eq!(config.databases.len(), 3);
        // Section names fold to lowercase, in file order; every database is
        // configured in full — nothing is inherited from anything.
        assert_eq!(config.databases[0].name, "main");
        assert_eq!(config.databases[1].name, "legacy");
        assert_eq!(config.databases[1].db.user, "scott");
        assert_eq!(config.databases[1].db.schemas, vec!["MES".to_string()]);
        assert_eq!(config.databases[1].db.pool_size, 5);
        assert_eq!(config.databases[2].name, "warehouse");
        // Not spelled out, not inherited: the named connection's user is the
        // schema default.
        assert_eq!(config.databases[2].db.schemas, vec!["WH".to_string()]);
        assert_eq!(config.databases[2].db.anon_role, None);
    }

    #[test]
    fn rejects_unknown_sections_and_bad_database_names() {
        // The known groups keep parsing.
        assert!(AppConfig::from_toml(&format!("{MINIMAL}\n[queries]\npath = \"x\"\n")).is_ok());

        let error = AppConfig::from_toml(&format!(
            "{MINIMAL}\n[db.rpc]\nuri = \"oracle://a:b@h:1/s\"\n"
        ))
        .unwrap_err();
        assert!(error.to_string().contains("rpc"), "{error}");

        let error = AppConfig::from_toml(&format!(
            "{MINIMAL}\n[db.\"bad name!\"]\nuri = \"oracle://a:b@h:1/s\"\n"
        ))
        .unwrap_err();
        assert!(
            error.to_string().contains("not a valid database name"),
            "{error}"
        );

        // A scalar `[db]` group (without sub-tables) is not a database.
        let error = AppConfig::from_toml("db = \"oops\"\n").unwrap_err();
        assert!(error.to_string().contains("[db]"), "{error}");
    }

    #[test]
    fn every_database_needs_its_own_uri() {
        let error = AppConfig::from_toml("[db.main]\nschemas = [\"MES\"]\n").unwrap_err();
        assert!(error.to_string().contains("db.main"), "{error}");
        assert!(error.to_string().contains("uri"), "{error}");
    }

    #[test]
    fn pool_settings_are_validated() {
        let error = AppConfig::from_toml("[db.main]\nuri = \"oracle://a:b@h:1/s\"\npool = 0\n")
            .unwrap_err();
        assert!(error.to_string().contains("at least 1"), "{error}");

        let error = AppConfig::from_toml(
            "[db.main]\nuri = \"oracle://a:b@h:1/s\"\npool = 5\npool-min = 9\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("pool-min"), "{error}");
    }

    #[test]
    fn config_files_may_start_with_a_bom() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("orest-bom-{unique}.toml"));
        std::fs::write(
            &path,
            "\u{feff}[db.main]\nuri = \"oracle://api:secret@dbhost:1521/orclpdb\"\n[server]\nport = 3100\n",
        )
        .unwrap();
        let config = AppConfig::load(Some(&path)).unwrap();
        assert_eq!(config.databases[0].db.user, "api");
        assert_eq!(config.server.port, 3100);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn environment_overrides_reach_the_right_groups() {
        let mut table = toml::from_str::<toml::Table>(MINIMAL).unwrap();
        let overrides: Vec<(String, String)> = vec![
            (
                "PGRST_DB_URI".to_string(),
                "oracle://env:pw@envhost:1/ENV".to_string(),
            ),
            ("PGRST_DB_POOL".to_string(), "7".to_string()),
            (
                "PGRST_JWT_SECRET".to_string(),
                "1234567890123456".to_string(),
            ),
            ("OREST_SERVER_PORT".to_string(), "3200".to_string()),
            ("PGRST_LOG_LEVEL".to_string(), "debug".to_string()),
            (
                "OREST_DB_LEGACY_URI".to_string(),
                "oracle://x:y@h:1/s".to_string(),
            ),
        ];
        // The variables are injected instead of set on the process: parallel
        // tests read the same environment, so `std::env::set_var` here would
        // leak into whichever test happens to parse a configuration at the
        // same moment.
        apply_env_from(overrides.iter().cloned(), &mut table);
        let mut config = AppConfig::build(table).unwrap();
        apply_db_env_from(overrides.iter().cloned(), &mut config).unwrap();
        // The database overrides patch the first declared database; the
        // process-level ones land on their groups.
        assert_eq!(config.databases[0].db.user, "env");
        assert_eq!(config.databases[0].db.pool_size, 7);
        // A numeric-looking secret stays a string.
        assert_eq!(config.auth.jwt_secret.as_deref(), Some("1234567890123456"));
        assert_eq!(config.server.port, 3200);
        assert_eq!(config.log_level, "debug");
    }

    #[test]
    fn disabled_methods_are_validated_and_normalized() {
        // Runs through `RawDb::finish` directly: going through
        // `AppConfig::from_toml` would read the process environment, which
        // the parallel environment-override tests also write to.
        fn finish_db(toml_text: &str) -> Result<Vec<String>, ConfigError> {
            let raw: RawDb = toml::from_str(toml_text).unwrap();
            raw.finish("db.main").map(|db| db.disabled_methods)
        }

        let disabled = finish_db(
            "uri = \"oracle://api:secret@dbhost:1521/orclpdb\"\ndisabled-methods = [\"Delete\", \"GET\", \"delete\"]",
        )
        .unwrap();
        assert_eq!(disabled, vec!["DELETE".to_string(), "GET".to_string()]);

        for (text, message) in [
            (r#"disabled-methods = ["OPTIONS"]"#, "OPTIONS"),
            (r#"disabled-methods = ["PURGE"]"#, "PURGE"),
            (r#"disabled-methods = [""]"#, "empty"),
        ] {
            let error = finish_db(&format!(
                "uri = \"oracle://api:secret@dbhost:1521/orclpdb\"\n{text}"
            ))
            .unwrap_err()
            .to_string();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn environment_disables_database_methods() {
        let mut config = AppConfig::build(toml::from_str::<toml::Table>(MINIMAL).unwrap()).unwrap();
        apply_db_env_from(
            [(
                "PGRST_DB_DISABLED_METHODS".to_string(),
                "delete, patch".to_string(),
            )]
            .into_iter(),
            &mut config,
        )
        .unwrap();
        let db = &config.databases[0].db;
        assert_eq!(
            db.disabled_methods,
            vec!["DELETE".to_string(), "PATCH".to_string()]
        );
    }

    #[test]
    fn head_is_folded_into_get() {
        let raw: RawDb =
            toml::from_str("uri = \"oracle://a:b@h:1/s\"\ndisabled-methods = [\"head\"]").unwrap();
        let db = raw.finish("db.main").unwrap();
        assert_eq!(db.disabled_methods, vec!["GET".to_string()]);
        assert!(db.disables_method("GET"));
        assert!(db.disables_method("HEAD"));
    }

    #[test]
    fn environment_only_deployments_get_the_default_schema() {
        let mut config = AppConfig::default();
        apply_db_env_from(
            [(
                "PGRST_DB_URI".to_string(),
                "oracle://api:secret@dbhost:1521/orclpdb".to_string(),
            )]
            .into_iter(),
            &mut config,
        )
        .unwrap();
        assert_eq!(config.databases.len(), 1);
        assert_eq!(config.databases[0].name, "main");
        assert_eq!(config.databases[0].db.schemas, vec!["API".to_string()]);
    }

    #[test]
    fn list_environment_overrides_parse_as_arrays() {
        let mut table = toml::from_str::<toml::Table>(MINIMAL).unwrap();
        let vars: Vec<(String, String)> = vec![
            (
                "PGRST_SERVER_CORS_ALLOWED_ORIGINS".to_string(),
                "https://a.example, https://b.example".to_string(),
            ),
            (
                "PGRST_QUERIES_SCRIPTS".to_string(),
                "reports/*,ops/health".to_string(),
            ),
        ];
        apply_env_from(vars.into_iter(), &mut table);
        let config = AppConfig::build(table).unwrap();
        assert_eq!(
            config.server.cors_allowed_origins,
            vec![
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ]
        );
        assert_eq!(config.queries.scripts.len(), 2);
        assert_eq!(config.queries.scripts[1].name, "health");
    }
}
