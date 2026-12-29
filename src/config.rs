//! Configuration.
//!
//! Environment variables and configuration file keys follow PostgREST
//! (`PGRST_*` / the same names without the prefix in the config file) so that
//! existing deployments can be migrated by changing only the connection
//! string. Oracle specific knobs use the `OREST_*` prefix.

use std::collections::HashMap;
use std::path::Path;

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

/// How database identifiers are matched and rendered in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdentifierCase {
    /// Use the identifier spelling stored in the data dictionary (default).
    #[default]
    Preserve,
    /// Lowercase identifiers in JSON output, case-insensitive lookups.
    Lower,
}

impl IdentifierCase {
    fn parse(value: &str) -> Result<Self, ConfigError> {
        match value {
            "preserve" => Ok(Self::Preserve),
            "lower" => Ok(Self::Lower),
            other => Err(ConfigError::Invalid(format!(
                "db-identifier-case must be 'preserve' or 'lower', got '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenApiMode {
    FollowPrivileges,
    IgnorePrivileges,
    Disabled,
}

#[derive(Debug, Clone)]
pub struct DbConfig {
    pub uri: String,
    pub user: String,
    pub password: String,
    /// Oracle connect string, for example `dbhost:1521/orclpdb`.
    pub connect_string: String,
    pub pool_size: u32,
    pub pool_min: u32,
    /// `db-pool-acquisition-timeout` / `db-pool-timeout`: seconds to wait for a
    /// free pool slot before the request fails with PGRST003.
    pub pool_acquisition_timeout: u64,
    /// `db-pool-max-lifetime`: seconds after which the pool connections are
    /// recycled; 0 disables the recycling.
    pub pool_max_lifetime: u64,
    /// `db-pool-max-idletime`: seconds of inactivity after which the pool
    /// connections are recycled; 0 disables the recycling.
    pub pool_max_idletime: u64,
    /// Exposed schemas; the first one is the default (`Accept-Profile`).
    pub schemas: Vec<String>,
    pub extra_search_path: Vec<String>,
    pub anon_role: Option<String>,
    pub max_rows: Option<u64>,
    pub pre_request: Option<String>,
    pub statement_timeout_ms: Option<u64>,
    pub identifier_case: IdentifierCase,
    /// Publish the JWT claims to `SYS_CONTEXT('OREST', ...)` on every request.
    /// Requires `CREATE CONTEXT OREST USING ...` in the database, so it is off
    /// by default.
    pub jwt_context: bool,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub cors_allowed_origins: Vec<String>,
    pub openapi_mode: OpenApiMode,
    /// `server-reload-token`: shared secret required by `POST /_reload`. When it
    /// is absent the endpoint is disabled (404), so a reload can never be
    /// triggered by an unauthenticated caller.
    pub reload_token: Option<String>,
}

/// Custom query scripts (`/_QUERIES/{location}/{name}`).
#[derive(Debug, Clone, Default)]
pub struct QueriesConfig {
    /// `queries-path`: directory that holds `<location>/<name>.read.sql`.
    /// Disabled when unset.
    pub path: Option<String>,
    /// `queries-restrict`: default-deny access control for scripts. Needs a JWT
    /// secret; without one the ACL stays off and a warning is logged.
    pub restrict: bool,
    /// `queries-scripts`: `location/name` pairs, `*` matching anything.
    pub scripts: Vec<ScriptRule>,
}

/// One `queries-scripts` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRule {
    pub location: String,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct AuthConfig {
    pub jwt_secret: Option<String>,
    pub jwt_aud: Option<String>,
    /// Claim holding the database role, `role` by default.
    pub role_claim_key: String,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub db: DbConfig,
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub queries: QueriesConfig,
    pub log_level: String,
    pub verbose_errors: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            db: DbConfig {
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
                max_rows: None,
                pre_request: None,
                statement_timeout_ms: None,
                identifier_case: IdentifierCase::Preserve,
                jwt_context: false,
            },
            server: ServerConfig {
                host: "127.0.0.1".to_string(),
                port: 3000,
                cors_allowed_origins: Vec::new(),
                openapi_mode: OpenApiMode::FollowPrivileges,
                reload_token: None,
            },
            queries: QueriesConfig::default(),
            auth: AuthConfig {
                jwt_secret: None,
                jwt_aud: None,
                role_claim_key: "role".to_string(),
            },
            log_level: "info".to_string(),
            verbose_errors: true,
        }
    }
}

impl AppConfig {
    /// Loads the configuration from an optional PostgREST-style config file,
    /// then applies the `PGRST_*` / `OREST_*` environment variables on top.
    pub fn load(config_path: Option<&Path>) -> Result<Self, ConfigError> {
        let mut values = HashMap::new();
        if let Some(path) = config_path {
            values.extend(read_config_file(path)?);
        }
        for (key, value) in std::env::vars() {
            if let Some(name) = key.strip_prefix("PGRST_") {
                values.insert(normalize_key(name), value);
            } else if let Some(name) = key.strip_prefix("OREST_") {
                values.insert(normalize_key(name), value);
            }
        }
        Self::from_values(&values)
    }

    pub fn from_values(values: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let mut config = Self::default();

        if let Some(uri) = values.get("db-uri") {
            let parsed = DbUri::parse(uri)?;
            config.db.user = parsed.user;
            config.db.password = parsed.password;
            config.db.connect_string = parsed.connect_string;
            config.db.uri = uri.clone();
        } else {
            return Err(ConfigError::Invalid(
                "db-uri is required (for example oracle://user:password@host:1521/service)".into(),
            ));
        }

        if let Some(value) = values.get("db-schemas") {
            config.db.schemas = split_list(value);
        }
        if config.db.schemas.is_empty() {
            config.db.schemas = vec![config.db.user.to_uppercase()];
        }

        if let Some(value) = values.get("db-extra-search-path") {
            config.db.extra_search_path = split_list(value);
        }
        if let Some(value) = values.get("db-anon-role") {
            config.db.anon_role = Some(value.clone());
        }
        if let Some(value) = values.get("db-pool") {
            config.db.pool_size = parse_number("db-pool", value)?;
        }
        if let Some(value) = values.get("db-pool-min") {
            config.db.pool_min = parse_number("db-pool-min", value)?;
        }
        // PostgREST renamed `db-pool-timeout` to `db-pool-acquisition-timeout`;
        // both names are accepted, the new one wins.
        if let Some(value) = values
            .get("db-pool-acquisition-timeout")
            .or_else(|| values.get("db-pool-timeout"))
        {
            config.db.pool_acquisition_timeout =
                parse_number("db-pool-acquisition-timeout", value)?;
        }
        if let Some(value) = values.get("db-pool-max-lifetime") {
            config.db.pool_max_lifetime = parse_number("db-pool-max-lifetime", value)?;
        }
        if let Some(value) = values.get("db-pool-max-idletime") {
            config.db.pool_max_idletime = parse_number("db-pool-max-idletime", value)?;
        }
        if let Some(value) = values.get("db-max-rows") {
            config.db.max_rows = Some(parse_number("db-max-rows", value)?);
        }
        if let Some(value) = values.get("db-pre-request") {
            config.db.pre_request = Some(value.clone());
        }
        if let Some(value) = values.get("db-statement-timeout") {
            config.db.statement_timeout_ms = Some(parse_number("db-statement-timeout", value)?);
        }
        if let Some(value) = values.get("db-identifier-case") {
            config.db.identifier_case = IdentifierCase::parse(value)?;
        }
        if let Some(value) = values.get("db-jwt-context") {
            config.db.jwt_context = value != "false";
        }
        if let Some(value) = values.get("jwt-secret") {
            config.auth.jwt_secret = Some(value.clone());
        }
        if let Some(value) = values.get("jwt-aud") {
            config.auth.jwt_aud = Some(value.clone());
        }
        if let Some(value) = values.get("jwt-role-claim-key") {
            config.auth.role_claim_key = value.trim_matches('"').trim_matches('.').to_string();
        }
        if let Some(value) = values.get("server-host") {
            config.server.host = value.clone();
        }
        if let Some(value) = values.get("server-port") {
            config.server.port = parse_number("server-port", value)?;
        }
        if let Some(value) = values.get("server-cors-allowed-origins") {
            config.server.cors_allowed_origins = split_list(value);
        }
        if let Some(value) = values.get("server-reload-token") {
            let trimmed = value.trim();
            config.server.reload_token = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(value) = values.get("queries-path") {
            let trimmed = value.trim();
            config.queries.path = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(value) = values.get("queries-restrict") {
            config.queries.restrict = value != "false";
        }
        if let Some(value) = values.get("queries-scripts") {
            config.queries.scripts = parse_script_rules(value)?;
        }
        if let Some(value) = values.get("openapi-mode") {
            config.server.openapi_mode = match value.as_str() {
                "follow-privileges" => OpenApiMode::FollowPrivileges,
                "ignore-privileges" => OpenApiMode::IgnorePrivileges,
                "disabled" => OpenApiMode::Disabled,
                other => {
                    return Err(ConfigError::Invalid(format!(
                        "openapi-mode must be follow-privileges, ignore-privileges or disabled, got '{other}'"
                    )));
                }
            };
        }
        if let Some(value) = values.get("log-level") {
            config.log_level = value.clone();
        }
        if let Some(value) = values.get("db-verbose-errors") {
            config.verbose_errors = value != "false";
        }

        if config.db.pool_min > config.db.pool_size {
            return Err(ConfigError::Invalid(
                "db-pool-min cannot be greater than db-pool".into(),
            ));
        }
        if config.db.pool_size == 0 {
            return Err(ConfigError::Invalid("db-pool must be at least 1".into()));
        }
        Ok(config)
    }
}

/// Parsed `oracle://user:password@host:port/service` connection URI.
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
                    "db-uri must look like oracle://user:password@host:port/service, got '{uri}'"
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
                "db-uri is missing the database user".into(),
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

fn normalize_key(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

fn parse_number<T: std::str::FromStr>(key: &str, value: &str) -> Result<T, ConfigError> {
    value
        .trim()
        .parse()
        .map_err(|_| ConfigError::Invalid(format!("{key} must be a number, got '{value}'")))
}

/// `queries-scripts` is a comma-separated list of `location/name` pairs, with
/// `*` matching anything. The character set matches the URL segments the
/// scripts are addressed by, so a rule can never silently fail to match.
fn parse_script_rules(value: &str) -> Result<Vec<ScriptRule>, ConfigError> {
    let mut rules = Vec::new();
    for entry in value.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((location, name)) = entry.split_once('/') else {
            return Err(ConfigError::Invalid(format!(
                "queries-scripts entries must look like location/name, got '{entry}'"
            )));
        };
        if !is_script_rule_part(location) || !is_script_rule_part(name) {
            return Err(ConfigError::Invalid(format!(
                "invalid queries-scripts entry '{entry}'"
            )));
        }
        rules.push(ScriptRule {
            location: location.to_string(),
            name: name.to_string(),
        });
    }
    Ok(rules)
}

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

fn read_config_file(path: &Path) -> Result<HashMap<String, String>, ConfigError> {
    let content = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let mut values = HashMap::new();
    // Windows editors happily write a UTF-8 BOM, which would otherwise become
    // part of the first key.
    for line in content.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            values.insert(normalize_key(key.trim()), unquote(value.trim()));
        }
    }
    Ok(values)
}

/// Strips one layer of matching quotes, which is how the example configuration
/// and the PostgREST documentation spell values (`key = "value"`).
fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && (bytes[0] == b'"' || bytes[0] == b'\'')
        && bytes[bytes.len() - 1] == bytes[0]
    {
        return value[1..value.len() - 1].to_string();
    }
    value.to_string()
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

    #[test]
    fn defaults_schema_to_user() {
        let mut values = HashMap::new();
        values.insert(
            "db-uri".to_string(),
            "oracle://api:secret@dbhost:1521/orclpdb".to_string(),
        );
        let config = AppConfig::from_values(&values).unwrap();
        assert_eq!(config.db.schemas, vec!["API".to_string()]);
        assert_eq!(config.server.port, 3000);
    }

    fn uri_only() -> HashMap<String, String> {
        let mut values = HashMap::new();
        values.insert(
            "db-uri".to_string(),
            "oracle://api:secret@dbhost:1521/orclpdb".to_string(),
        );
        values
    }

    #[test]
    fn pool_defaults_match_postgrest() {
        let config = AppConfig::from_values(&uri_only()).unwrap();
        assert_eq!(config.db.pool_size, 10);
        assert_eq!(config.db.pool_acquisition_timeout, 10);
        assert_eq!(config.db.pool_max_lifetime, 1800);
        assert_eq!(config.db.pool_max_idletime, 30);
    }

    #[test]
    fn parses_the_pool_settings() {
        let mut values = uri_only();
        for (key, value) in [
            ("db-pool", "20"),
            ("db-pool-acquisition-timeout", "5"),
            ("db-pool-max-lifetime", "600"),
            ("db-pool-max-idletime", "15"),
        ] {
            values.insert(key.to_string(), value.to_string());
        }
        let config = AppConfig::from_values(&values).unwrap();
        assert_eq!(config.db.pool_size, 20);
        assert_eq!(config.db.pool_acquisition_timeout, 5);
        assert_eq!(config.db.pool_max_lifetime, 600);
        assert_eq!(config.db.pool_max_idletime, 15);
    }

    #[test]
    fn accepts_the_legacy_pool_timeout_name() {
        let mut values = uri_only();
        values.insert("db-pool-timeout".to_string(), "4".to_string());
        assert_eq!(
            AppConfig::from_values(&values)
                .unwrap()
                .db
                .pool_acquisition_timeout,
            4
        );

        // When both names are present the current one wins.
        values.insert("db-pool-acquisition-timeout".to_string(), "7".to_string());
        assert_eq!(
            AppConfig::from_values(&values)
                .unwrap()
                .db
                .pool_acquisition_timeout,
            7
        );
    }

    #[test]
    fn rejects_an_empty_pool() {
        let mut values = uri_only();
        values.insert("db-pool".to_string(), "0".to_string());
        values.insert("db-pool-min".to_string(), "0".to_string());
        assert!(AppConfig::from_values(&values).is_err());
    }

    #[test]
    fn env_style_key_normalization() {
        assert_eq!(
            normalize_key("DB_EXTRA_SEARCH_PATH"),
            "db-extra-search-path"
        );
    }

    #[test]
    fn parses_the_query_script_settings() {
        let mut values = uri_only();
        values.insert("queries-path".to_string(), " ./queries ".to_string());
        values.insert("queries-restrict".to_string(), "true".to_string());
        values.insert(
            "queries-scripts".to_string(),
            "reports/*, ops/health".to_string(),
        );

        let config = AppConfig::from_values(&values).unwrap();
        assert_eq!(config.queries.path.as_deref(), Some("./queries"));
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

        // An empty path switches the feature off instead of exposing the cwd.
        values.insert("queries-path".to_string(), "  ".to_string());
        let config = AppConfig::from_values(&values).unwrap();
        assert_eq!(config.queries.path, None);
    }

    #[test]
    fn rejects_a_malformed_query_script_rule() {
        let mut values = uri_only();
        values.insert("queries-scripts".to_string(), "reports".to_string());
        assert!(AppConfig::from_values(&values).is_err());

        values.insert("queries-scripts".to_string(), "../x/active".to_string());
        assert!(AppConfig::from_values(&values).is_err());
    }

    #[test]
    fn list_parsing_ignores_blank_entries() {
        assert_eq!(split_list("api, , other "), vec!["api", "other"]);
    }

    #[test]
    fn config_files_may_start_with_a_bom() {
        let path = std::env::temp_dir().join("orest-bom-test.conf");
        std::fs::write(
            &path,
            "\u{feff}db-uri = \"oracle://api:secret@dbhost:1521/orclpdb\"\nserver-port = \"3100\"\nserver-host = \"127.0.0.1\"\n",
        )
        .unwrap();
        let config = AppConfig::load(Some(&path)).unwrap();
        assert_eq!(config.db.user, "api");
        assert_eq!(config.server.port, 3100);
        assert_eq!(config.server.host, "127.0.0.1");
        let _ = std::fs::remove_file(path);
    }
}
