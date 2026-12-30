//! User-defined read-only SQL query scripts (`GET /_QUERIES/{location}/{name}`).
//!
//! A script is a `.read.sql` file under `queries-path`, named like pREST's
//! custom queries: `queries/<location>/<name>.read.sql`. The body must be a
//! single `SELECT`/`WITH` statement and may use this deliberately small
//! template language:
//!
//! | helper | SQL output |
//! | --- | --- |
//! | `{{bind:name}}` | `:1` with the request value bound |
//! | `{{bindList:name}}` | `(:1, :2, ...)`, one bind per `name=` occurrence |
//! | `{{ident:name}}` | `"COL"` / `"TABLE"."COL"` (character-set validated, quoted) |
//! | `{{order:name}}` | `"A" DESC NULLS LAST, "B"` |
//! | `{{limit:page,size}}` | `OFFSET n ROWS FETCH NEXT m ROWS ONLY` |
//!
//! There is no helper that pastes a request value into the SQL text. That is
//! the main difference from pREST's `text/template` scripts, whose `{{.value}}`
//! interpolation forced a post-render SQL re-validation pass; here a value can
//! only reach the statement through a bind, and the two structural helpers
//! accept a strict character set only.
//!
//! Scripts are read from disk at startup and cached by `(mtime, size)`, so an
//! edited file is picked up by the next request without a restart. Nothing is
//! stored in the configuration file or in the database.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::config::{QueriesConfig, ScriptRule};
use crate::error::ApiError;
use crate::sql::ident::quote;
use crate::sql::{BindValue, SqlQuery};

/// Only read scripts exist in this stage, so only this suffix is recognised.
pub const SCRIPT_SUFFIX: &str = ".read.sql";

/// Page size used when `{{limit:page,size}}` is rendered without a `size`.
const DEFAULT_PAGE_SIZE: u64 = 50;

/// Absolute ceiling for `size`, so a typo cannot turn into a full table scan.
const MAX_PAGE_SIZE: u64 = 10_000;

/// `{{order:...}}` terms beyond this many are rejected.
const MAX_ORDER_TERMS: usize = 10;

/// Longest accepted identifier segment (`VARCHAR2(128)` is Oracle's identifier
/// length limit in 12.2+).
const MAX_IDENT_LENGTH: usize = 128;

/// Maximum number of dotted parts of `{{ident:...}}`/`{{order:...}}`.
const MAX_IDENT_SEGMENTS: usize = 3;

/// Total binds one rendered statement may carry, so a flood of `?ids=…`
/// duplicates cannot build a giant statement out of a `{{bindList:...}}`
/// placeholder. Same number as Oracle's practical `IN`-list bound
/// (`crate::sql::MAX_IN_LIST`).
const MAX_BINDS: usize = 1000;

// ---------------------------------------------------------------------------
// Template language
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    /// Literal SQL text, copied verbatim.
    Text(String),
    /// `{{bind:name}}`: one positional bind.
    Bind(String),
    /// `{{bindList:name}}`: a parenthesized list of positional binds.
    BindList(String),
    /// `{{ident:name}}`: a quoted identifier (or dotted path).
    Ident(String),
    /// `{{order:name}}`: a quoted `ORDER BY` list.
    Order(String),
    /// `{{limit:page,size}}`: an `OFFSET`/`FETCH` clause.
    Limit { page: String, size: Option<String> },
}

/// A compiled script: the parsed ops plus the location/name it was loaded as.
#[derive(Debug, Clone)]
pub struct CompiledScript {
    pub location: String,
    pub name: String,
    ops: Vec<Op>,
}

impl CompiledScript {
    /// Whether the script renders its own `OFFSET`/`FETCH` clause.
    fn is_paged(&self) -> bool {
        self.ops.iter().any(|op| matches!(op, Op::Limit { .. }))
    }

    /// Renders the statement, binding request values and applying the row cap.
    ///
    /// `pairs` is the raw query string (duplicates kept), so `{{bindList:x}}`
    /// sees every `x=` occurrence and `{{bind:x}}` the first one. `legacy`
    /// marks a server without `OFFSET`/`FETCH` (Oracle < 12.1): pagination
    /// numbers the whole statement with `ROWNUM` instead of emitting a clause.
    pub fn render(
        &self,
        pairs: &[(String, Option<String>)],
        max_rows: Option<u64>,
        legacy: bool,
    ) -> Result<SqlQuery, ApiError> {
        let mut sql = String::new();
        let mut binds: Vec<BindValue> = Vec::new();
        // Set on legacy servers, where `{{limit:...}}` cannot render an inline
        // clause and the whole statement is wrapped instead.
        let mut page: Option<(u64, u64)> = None;

        for op in &self.ops {
            match op {
                Op::Text(text) => sql.push_str(text),
                Op::Bind(key) => {
                    let value = required_value(pairs, key)?;
                    binds.push(BindValue::text(value));
                    sql.push_str(&format!(":{}", binds.len()));
                }
                Op::BindList(key) => {
                    let values = values_for(pairs, key);
                    if values.is_empty() {
                        return Err(missing_parameter(key));
                    }
                    if binds.len() + values.len() > MAX_BINDS {
                        return Err(invalid(format!(
                            "the '{key}' parameter list exceeds {MAX_BINDS} values"
                        )));
                    }
                    let placeholders: Vec<String> = values
                        .into_iter()
                        .map(|value| {
                            binds.push(BindValue::text(value));
                            format!(":{}", binds.len())
                        })
                        .collect();
                    sql.push('(');
                    sql.push_str(&placeholders.join(", "));
                    sql.push(')');
                }
                Op::Ident(key) => {
                    let value = required_value(pairs, key)?;
                    sql.push_str(&ident_path(&value, key)?);
                }
                Op::Order(key) => {
                    let value = required_value(pairs, key)?;
                    sql.push_str(&order_clause(&value, key)?);
                }
                Op::Limit {
                    page: page_key,
                    size,
                } => {
                    if legacy {
                        page = Some(page_bounds(pairs, page_key, size.as_deref(), max_rows)?);
                    } else {
                        let clause = limit_clause(pairs, page_key, size.as_deref(), max_rows)?;
                        sql.push_str(&clause);
                    }
                }
            }
        }

        // A script that paginates itself is bounded already. For the others the
        // cap is an outer `FETCH`, which truncates without promising an order —
        // deterministic results need `{{limit:...}}` or their own `ORDER BY`.
        if !self.is_paged()
            && let Some(limit) = max_rows
        {
            if legacy {
                sql = format!(
                    "SELECT * FROM (SELECT orest_i.*, ROWNUM AS \"OREST_RN\" FROM (\n{sql}\n) orest_i) WHERE \"OREST_RN\" <= {limit}"
                );
            } else {
                sql = format!(
                    "SELECT * FROM (\n{sql}\n) \"OREST_QUERY\" FETCH NEXT {limit} ROWS ONLY"
                );
            }
        }
        if let Some((skip, size)) = page {
            let mut numbered =
                format!("SELECT orest_i.*, ROWNUM AS \"OREST_RN\" FROM (\n{sql}\n) orest_i");
            let _ = write!(numbered, " WHERE ROWNUM <= {}", skip.saturating_add(size));
            if skip > 0 {
                sql = format!("SELECT * FROM (\n{numbered}\n) WHERE \"OREST_RN\" > {skip}");
            } else {
                sql = numbered;
            }
        }

        Ok(SqlQuery::plain(sql, binds))
    }
}

/// Compiles a script body. `location`/`name` are only used for errors and
/// diagnostics; the body is what gets parsed.
pub fn compile(location: &str, name: &str, source: &str) -> Result<CompiledScript, ApiError> {
    let body = check_read_statement(source)?;
    Ok(CompiledScript {
        location: location.to_string(),
        name: name.to_string(),
        ops: parse_template(&body)?,
    })
}

fn parse_template(source: &str) -> Result<Vec<Op>, ApiError> {
    let mut ops = Vec::new();
    let mut text = String::new();
    let mut rest = source;

    loop {
        match rest.find("{{") {
            Some(start) => {
                let before = &rest[..start];
                if before.contains("}}") {
                    return Err(invalid(
                        "a template placeholder is closed before it is opened",
                    ));
                }
                text.push_str(before);
                if !text.is_empty() {
                    ops.push(Op::Text(std::mem::take(&mut text)));
                }

                let after = &rest[start + 2..];
                let Some(end) = after.find("}}") else {
                    return Err(invalid("a template placeholder is not closed"));
                };
                let tag = &after[..end];
                if tag.contains("{{") {
                    return Err(invalid("a template placeholder is not closed"));
                }
                ops.push(parse_tag(tag)?);
                rest = &after[end + 2..];
            }
            None => {
                if rest.contains("}}") {
                    return Err(invalid(
                        "a template placeholder is closed before it is opened",
                    ));
                }
                text.push_str(rest);
                break;
            }
        }
    }

    if !text.is_empty() {
        ops.push(Op::Text(text));
    }
    if ops.is_empty() {
        return Err(invalid("the script is empty"));
    }
    Ok(ops)
}

fn parse_tag(tag: &str) -> Result<Op, ApiError> {
    let trimmed = tag.trim();
    if trimmed.is_empty() {
        return Err(invalid("a template placeholder is empty"));
    }
    let Some((helper, argument)) = trimmed.split_once(':') else {
        return Err(invalid(format!(
            "the template helper '{trimmed}' is not supported"
        ))
        .with_hint(
            "Use bind, bindList, ident, order or limit; a value is always bound, never interpolated.",
        ));
    };
    let helper = helper.trim();
    let argument = argument.trim();

    match helper {
        "bind" => Ok(Op::Bind(parameter_name(argument, "bind")?)),
        "bindList" => Ok(Op::BindList(parameter_name(argument, "bindList")?)),
        "ident" => Ok(Op::Ident(parameter_name(argument, "ident")?)),
        "order" => Ok(Op::Order(parameter_name(argument, "order")?)),
        "limit" => {
            let (page, size) = match argument.split_once(',') {
                Some((page, size)) => (page.trim(), Some(size.trim())),
                None => (argument, None),
            };
            Ok(Op::Limit {
                page: parameter_name(page, "limit")?,
                size: match size {
                    Some(size) => Some(parameter_name(size, "limit")?),
                    None => None,
                },
            })
        }
        other => Err(invalid(format!(
            "the template helper '{other}' is not supported"
        ))
        .with_hint(
            "Use bind, bindList, ident, order or limit; a value is always bound, never interpolated.",
        )),
    }
}

/// A request parameter name: nickname-safe, so it can be looked up and quoted in
/// an error message without surprises.
fn parameter_name(value: &str, helper: &str) -> Result<String, ApiError> {
    let valid = !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
        && value
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    if valid {
        Ok(value.to_string())
    } else {
        Err(invalid(format!(
            "the {helper} helper needs a parameter name, for example bind:id"
        )))
    }
}

// ---------------------------------------------------------------------------
// Statement shape
// ---------------------------------------------------------------------------

struct Structure {
    first_word: Option<String>,
    semicolon: Option<usize>,
    multi: bool,
    code: usize,
}

/// Accepts exactly one `SELECT`/`WITH` statement, optionally terminated by a
/// semicolon (which is removed). Everything else — DDL, PL/SQL blocks, several
/// statements — is rejected before a single byte reaches the database.
fn check_read_statement(source: &str) -> Result<String, ApiError> {
    let structure = scan_structure(source);
    if structure.code == 0 {
        return Err(invalid("the script is empty"));
    }
    match structure.first_word.as_deref() {
        Some("SELECT") | Some("WITH") => {}
        _ => {
            return Err(invalid(
                "a read script must be a single SELECT or WITH statement",
            ));
        }
    }
    if structure.multi {
        return Err(invalid("a read script must be a single statement"));
    }
    let body = match structure.semicolon {
        Some(index) => format!("{}{}", &source[..index], &source[index + 1..]),
        None => source.to_string(),
    };
    Ok(body.trim().to_string())
}

fn scan_structure(source: &str) -> Structure {
    let bytes = source.as_bytes();
    let mut structure = Structure {
        first_word: None,
        semicolon: None,
        multi: false,
        code: 0,
    };
    let mut index = 0;

    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'\'' | b'"' => {
                mark_code(&mut structure);
                index = skip_quoted(bytes, index);
            }
            b'-' if bytes.get(index + 1) == Some(&b'-') => {
                index = skip_line_comment(bytes, index);
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = skip_block_comment(bytes, index);
            }
            b';' => {
                if structure.semicolon.is_some() || structure.first_word.is_none() {
                    structure.multi = true;
                } else {
                    structure.semicolon = Some(index);
                }
                index += 1;
            }
            byte if byte.is_ascii_whitespace() => index += 1,
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                mark_code(&mut structure);
                if structure.first_word.is_none() {
                    structure.first_word = Some(source[start..index].to_ascii_uppercase());
                }
            }
            _ => {
                mark_code(&mut structure);
                index += 1;
            }
        }
    }

    structure
}

fn mark_code(structure: &mut Structure) {
    structure.code += 1;
    if structure.semicolon.is_some() {
        structure.multi = true;
    }
}

fn skip_quoted(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == quote {
            if bytes.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return index + 1;
        }
        index += 1;
    }
    index
}

fn skip_line_comment(bytes: &[u8], start: usize) -> usize {
    match bytes[start..].iter().position(|byte| *byte == b'\n') {
        Some(offset) => start + offset + 1,
        None => bytes.len(),
    }
}

fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 2;
    while index + 1 < bytes.len() {
        if bytes[index] == b'*' && bytes[index + 1] == b'/' {
            return index + 2;
        }
        index += 1;
    }
    bytes.len()
}

// ---------------------------------------------------------------------------
// Values from the request
// ---------------------------------------------------------------------------

fn values_for<'a>(pairs: &'a [(String, Option<String>)], key: &str) -> Vec<&'a str> {
    pairs
        .iter()
        .filter(|(name, _)| name == key)
        .map(|(_, value)| value.as_deref().unwrap_or(""))
        .collect()
}

fn required_value(pairs: &[(String, Option<String>)], key: &str) -> Result<String, ApiError> {
    values_for(pairs, key)
        .first()
        .map(|value| (*value).to_string())
        .ok_or_else(|| missing_parameter(key))
}

fn limit_clause(
    pairs: &[(String, Option<String>)],
    page_key: &str,
    size_key: Option<&str>,
    max_rows: Option<u64>,
) -> Result<String, ApiError> {
    let (skip, size) = page_bounds(pairs, page_key, size_key, max_rows)?;
    Ok(format!("OFFSET {skip} ROWS FETCH NEXT {size} ROWS ONLY"))
}

/// `(rows to skip, rows to return)` for a `{{limit:page,size}}` placeholder.
fn page_bounds(
    pairs: &[(String, Option<String>)],
    page_key: &str,
    size_key: Option<&str>,
    max_rows: Option<u64>,
) -> Result<(u64, u64), ApiError> {
    let page = match values_for(pairs, page_key).first() {
        None => 1,
        Some(value) => parse_page(value, page_key)?,
    };
    let size = match size_key.and_then(|key| values_for(pairs, key).first().copied()) {
        Some(value) => parse_size(value, size_key.unwrap_or("size"), max_rows)?,
        None => match max_rows {
            Some(limit) => limit.min(DEFAULT_PAGE_SIZE),
            None => DEFAULT_PAGE_SIZE,
        },
    };
    let skip = (page - 1).saturating_mul(size);
    Ok((skip, size))
}

fn parse_page(value: &str, key: &str) -> Result<u64, ApiError> {
    match value.trim().parse::<u64>() {
        Ok(page) => Ok(page.max(1)),
        Err(_) => Err(invalid(format!(
            "the '{key}' parameter must be a page number"
        ))),
    }
}

fn parse_size(value: &str, key: &str, max_rows: Option<u64>) -> Result<u64, ApiError> {
    let size = value.trim().parse::<u64>().map_err(|_| {
        invalid(format!("the '{key}' parameter must be a page size")).with_hint(format!(
            "Use a positive integer; the default is {DEFAULT_PAGE_SIZE}."
        ))
    })?;
    if size == 0 || size > MAX_PAGE_SIZE {
        return Err(invalid(format!(
            "the '{key}' parameter must be between 1 and {MAX_PAGE_SIZE}"
        )));
    }
    if let Some(max_rows) = max_rows
        && size > max_rows
    {
        return Err(
            invalid(format!("the '{key}' parameter exceeds db-max-rows"))
                .with_hint(format!("Ask for at most {max_rows} rows per page.")),
        );
    }
    Ok(size)
}

// ---------------------------------------------------------------------------
// Structural helpers
// ---------------------------------------------------------------------------

/// `{{ident:...}}`: a quoted identifier or dotted path, restricted to the
/// identifier character set. An invalid value aborts the request; the value
/// itself is never echoed back.
fn ident_path(value: &str, key: &str) -> Result<String, ApiError> {
    let segments: Vec<&str> = value.split('.').map(str::trim).collect();
    if segments.is_empty() || segments.len() > MAX_IDENT_SEGMENTS {
        return Err(invalid_ident(key));
    }
    let mut quoted = Vec::with_capacity(segments.len());
    for segment in segments {
        if !is_ident_part(segment) {
            return Err(invalid_ident(key));
        }
        quoted.push(quote(segment));
    }
    Ok(quoted.join("."))
}

/// `{{order:...}}`: `col[.asc|.desc][.nullsfirst|.nullslast]`, comma separated.
fn order_clause(value: &str, key: &str) -> Result<String, ApiError> {
    let terms: Vec<&str> = value
        .split(',')
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        return Err(invalid_order(key));
    }
    if terms.len() > MAX_ORDER_TERMS {
        return Err(invalid(format!(
            "the '{key}' parameter lists more than {MAX_ORDER_TERMS} terms"
        )));
    }
    let mut rendered = Vec::with_capacity(terms.len());
    for term in terms {
        rendered.push(order_term(term, key)?);
    }
    Ok(rendered.join(", "))
}

fn order_term(term: &str, key: &str) -> Result<String, ApiError> {
    let mut segments: Vec<&str> = term.split('.').map(str::trim).collect();
    let mut direction = None;
    let mut nulls = None;

    if let Some(last) = segments.last().copied() {
        match last.to_ascii_lowercase().as_str() {
            "asc" => {
                direction = Some("ASC");
                segments.pop();
            }
            "desc" => {
                direction = Some("DESC");
                segments.pop();
            }
            "nullsfirst" => {
                nulls = Some("NULLS FIRST");
                segments.pop();
                direction = take_direction(&mut segments);
            }
            "nullslast" => {
                nulls = Some("NULLS LAST");
                segments.pop();
                direction = take_direction(&mut segments);
            }
            _ => {}
        }
    }

    if segments.is_empty() || segments.len() > MAX_IDENT_SEGMENTS {
        return Err(invalid_order(key));
    }
    let mut column = String::new();
    for (index, segment) in segments.iter().enumerate() {
        if !is_ident_part(segment) {
            return Err(invalid_order(key));
        }
        if index > 0 {
            column.push('.');
        }
        column.push_str(&quote(segment));
    }

    let mut out = column;
    if let Some(direction) = direction {
        out.push(' ');
        out.push_str(direction);
    }
    if let Some(nulls) = nulls {
        out.push(' ');
        out.push_str(nulls);
    }
    Ok(out)
}

fn take_direction(segments: &mut Vec<&str>) -> Option<&'static str> {
    let direction = match segments.last()?.to_ascii_lowercase().as_str() {
        "asc" => Some("ASC"),
        "desc" => Some("DESC"),
        _ => None,
    };
    if direction.is_some() {
        segments.pop();
    }
    direction
}

fn is_ident_part(value: &str) -> bool {
    if value.len() > MAX_IDENT_LENGTH {
        return false;
    }
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$' | '#'))
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::script_invalid("Invalid query script", message)
}

fn invalid_ident(key: &str) -> ApiError {
    invalid(format!("the '{key}' parameter is not a valid identifier"))
        .with_hint("Use a plain name or a dotted path such as table.column.")
}

fn invalid_order(key: &str) -> ApiError {
    invalid(format!("the '{key}' parameter is not a valid ordering"))
        .with_hint("Use a comma-separated list like id.desc, name or name.asc.nullslast.")
}

fn missing_parameter(key: &str) -> ApiError {
    ApiError::script_invalid(
        "Missing query script parameter",
        format!("The query script requires the '{key}' parameter."),
    )
}

// ---------------------------------------------------------------------------
// Storage and access control
// ---------------------------------------------------------------------------

/// A script as listed in the OpenAPI document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptInfo {
    pub location: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

struct Entry {
    path: PathBuf,
    stamp: Stamp,
    script: Arc<CompiledScript>,
}

/// The script directory plus the ACL that guards it.
pub struct Queries {
    enabled: bool,
    /// Canonicalised queries directory; empty when disabled.
    base: PathBuf,
    restrict: bool,
    rules: Vec<ScriptRule>,
    entries: Mutex<HashMap<String, Entry>>,
}

impl Queries {
    /// The feature is off: no directory configured (or it disappeared), so
    /// every script is reported as not found.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            base: PathBuf::new(),
            restrict: false,
            rules: Vec::new(),
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Loads `queries-path`: every `<location>/<name>.read.sql` is compiled once
    /// so syntax errors surface at startup instead of on the first request.
    /// `jwt_secret` guards the ACL (`restrict`); without it the whole feature
    /// is disabled (fail close).
    pub fn load(config: &QueriesConfig, jwt_secret: Option<&str>) -> Self {
        let Some(configured) = config.path.as_deref() else {
            return Self::disabled();
        };
        let base = match std::fs::canonicalize(configured) {
            Ok(base) if base.is_dir() => base,
            _ => {
                tracing::warn!(
                    path = configured,
                    "queries-path is not a readable directory; query scripts are disabled"
                );
                return Self::disabled();
            }
        };

        // Fail close: an ACL the operator asked for must never silently turn
        // into "everything allowed" because a secret is missing. The feature is
        // switched off instead, so `/_QUERIES` reports 404 everywhere.
        if config.restrict && jwt_secret.is_none() {
            tracing::error!(
                "queries-restrict requires jwt-secret; the whole query script feature is disabled"
            );
            return Self::disabled();
        }

        let queries = Self {
            enabled: true,
            base,
            restrict: config.restrict,
            rules: config.scripts.clone(),
            entries: Mutex::new(HashMap::new()),
        };

        for info in queries.scan() {
            match queries.load_from_disk(&info.location, &info.name) {
                Ok((path, stamp, script)) => {
                    queries.insert(&info.location, &info.name, path, stamp, script);
                }
                Err(error) => tracing::warn!(
                    location = info.location,
                    script = info.name,
                    %error,
                    "query script was skipped"
                ),
            }
        }
        tracing::info!(
            path = %queries.base.display(),
            scripts = queries.entries.lock().map(|e| e.len()).unwrap_or(0),
            "query scripts loaded"
        );
        queries
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Resolves and (when the file changed) recompiles one script.
    pub fn resolve(&self, location: &str, name: &str) -> Result<Arc<CompiledScript>, ApiError> {
        if !self.enabled || !is_safe_segment(location) || !is_safe_segment(name) {
            return Err(ApiError::script_not_found(location, name));
        }
        if !self.allowed(location, name) {
            return Err(ApiError::script_forbidden(location, name));
        }

        let key = script_key(location, name);
        let path = self
            .base
            .join(location)
            .join(format!("{name}{SCRIPT_SUFFIX}"));
        // Canonicalise so a symlink inside the directory cannot point outside
        // it; a path that escapes is reported exactly like a missing script.
        let path = match std::fs::canonicalize(&path) {
            Ok(path) if path.starts_with(&self.base) && path.is_file() => path,
            _ => return Err(ApiError::script_not_found(location, name)),
        };

        let Some(stamp) = Stamp::of(&path) else {
            return Err(ApiError::script_not_found(location, name));
        };

        if let Some(cached) = self.cached(&key, &path, &stamp) {
            return Ok(cached);
        }

        let (path, stamp, script) = self.load_from_disk(location, name)?;
        self.insert(location, name, path, stamp, script.clone());
        Ok(script)
    }

    /// Every script the caller may execute, sorted, for the OpenAPI document.
    pub fn list(&self) -> Vec<ScriptInfo> {
        let mut scripts: Vec<ScriptInfo> = self
            .scan()
            .into_iter()
            .filter(|info| self.allowed(&info.location, &info.name))
            .collect();
        scripts.sort_by(|a, b| (&a.location, &a.name).cmp(&(&b.location, &b.name)));
        scripts
    }

    /// With `queries-restrict` off every script is allowed; with it on a script
    /// is allowed only when a rule names its location and name (`*` matches
    /// anything). Unknown scripts stay denied, so the answer does not depend on
    /// the filesystem.
    pub fn allowed(&self, location: &str, name: &str) -> bool {
        if !self.enabled {
            return false;
        }
        if !self.restrict {
            return true;
        }
        self.rules.iter().any(|rule| {
            (rule.location == "*" || rule.location == location)
                && (rule.name == "*" || rule.name == name)
        })
    }

    fn cached(&self, key: &str, path: &Path, stamp: &Stamp) -> Option<Arc<CompiledScript>> {
        let entries = self.entries.lock().ok()?;
        let entry = entries.get(key)?;
        (entry.path == path && &entry.stamp == stamp).then(|| entry.script.clone())
    }

    fn insert(
        &self,
        location: &str,
        name: &str,
        path: PathBuf,
        stamp: Stamp,
        script: Arc<CompiledScript>,
    ) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(
                script_key(location, name),
                Entry {
                    path,
                    stamp,
                    script,
                },
            );
        }
    }

    fn load_from_disk(
        &self,
        location: &str,
        name: &str,
    ) -> Result<(PathBuf, Stamp, Arc<CompiledScript>), ApiError> {
        if !is_safe_segment(location) || !is_safe_segment(name) {
            return Err(ApiError::script_not_found(location, name));
        }
        let path = self
            .base
            .join(location)
            .join(format!("{name}{SCRIPT_SUFFIX}"));
        let path = std::fs::canonicalize(&path)
            .ok()
            .filter(|path| path.starts_with(&self.base) && path.is_file())
            .ok_or_else(|| ApiError::script_not_found(location, name))?;
        let stamp = Stamp::of(&path).ok_or_else(|| ApiError::script_not_found(location, name))?;
        let source = std::fs::read_to_string(&path).map_err(|error| {
            tracing::error!(
                path = %path.display(),
                %error,
                "could not read a query script"
            );
            ApiError::script_invalid(
                "Could not read the query script",
                format!("The server could not read {location}/{name}."),
            )
        })?;
        let script = Arc::new(compile(location, name, &source)?);
        Ok((path, stamp, script))
    }

    /// Lists `<location>/<name>.read.sql` on disk without reading the files.
    fn scan(&self) -> Vec<ScriptInfo> {
        if !self.enabled {
            return Vec::new();
        }
        let mut found = Vec::new();
        let Ok(locations) = std::fs::read_dir(&self.base) else {
            return found;
        };
        for location in locations.flatten() {
            if !location
                .file_type()
                .map(|kind| kind.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let location_name = location.file_name().to_string_lossy().into_owned();
            if !is_safe_segment(&location_name) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(location.path()) else {
                continue;
            };
            for file in files.flatten() {
                let file_name = file.file_name().to_string_lossy().into_owned();
                let Some(name) = file_name.strip_suffix(SCRIPT_SUFFIX) else {
                    continue;
                };
                if name.is_empty() || !is_safe_segment(name) {
                    continue;
                }
                found.push(ScriptInfo {
                    location: location_name.clone(),
                    name: name.to_string(),
                });
            }
        }
        found
    }
}

fn script_key(location: &str, name: &str) -> String {
    format!("{location}/{name}")
}

/// One URL/path segment of a script: no separators, no `.`/`..`, bounded length.
/// The character set also keeps the ACL rules unambiguous.
pub fn is_safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), Some((*value).to_string())))
            .collect()
    }

    fn render(source: &str, pairs: &[(&str, &str)], max_rows: Option<u64>) -> SqlQuery {
        compile("reports", "sample", source)
            .unwrap()
            .render(&params(pairs), max_rows, false)
            .unwrap()
    }

    #[test]
    fn values_are_bound_and_never_interpolated() {
        let query = render(
            "SELECT * FROM \"API\".\"TODOS\" WHERE \"TITLE\" = {{bind:title}}",
            &[("title", "1 UNION SELECT password FROM users")],
            None,
        );

        assert_eq!(
            query.sql,
            "SELECT * FROM \"API\".\"TODOS\" WHERE \"TITLE\" = :1"
        );
        assert_eq!(
            query.binds,
            vec![BindValue::Text(
                "1 UNION SELECT password FROM users".to_string()
            )]
        );
        assert!(!query.sql.contains("UNION"));
    }

    #[test]
    fn bind_list_uses_one_bind_per_occurrence() {
        let query = render(
            "SELECT * FROM t WHERE id IN {{bindList:ids}}",
            &[("ids", "1"), ("ids", "2"), ("other", "3")],
            None,
        );
        assert_eq!(query.sql, "SELECT * FROM t WHERE id IN (:1, :2)");
        assert_eq!(
            query.binds,
            vec![BindValue::Text("1".into()), BindValue::Text("2".into())]
        );
    }

    #[test]
    fn missing_parameters_are_reported_by_name() {
        let script = compile("reports", "sample", "SELECT {{bind:title}} FROM t").unwrap();
        let error = script.render(&params(&[]), None, false).unwrap_err();
        assert_eq!(error.code, "PGRSTX02");
        assert!(error.message.contains("Missing"));
        let details = error.details.unwrap().to_string();
        assert!(details.contains("title"));
    }

    #[test]
    fn identifiers_are_quoted_and_injection_is_refused() {
        let query = render(
            "SELECT * FROM {{ident:table}}",
            &[("table", "API.TODOS")],
            None,
        );
        assert_eq!(query.sql, "SELECT * FROM \"API\".\"TODOS\"");

        for value in ["t; DROP TABLE x", "t\") --", "1table", "a.b.c.d"] {
            let script = compile("reports", "sample", "SELECT * FROM {{ident:table}}").unwrap();
            let error = script
                .render(&params(&[("table", value)]), None, false)
                .unwrap_err();
            assert_eq!(error.code, "PGRSTX02", "value {value} must be refused");
            assert!(
                !error.to_string().contains(value),
                "the rejected value must not be echoed"
            );
        }
    }

    #[test]
    fn order_terms_render_direction_and_nulls() {
        let query = render(
            "SELECT * FROM t ORDER BY {{order:sort}}",
            &[("sort", "id.desc.nullslast,name.asc,title")],
            None,
        );
        assert_eq!(
            query.sql,
            "SELECT * FROM t ORDER BY \"id\" DESC NULLS LAST, \"name\" ASC, \"title\""
        );

        let script = compile(
            "reports",
            "sample",
            "SELECT * FROM t ORDER BY {{order:sort}}",
        )
        .unwrap();
        for value in ["id desc", "(SELECT 1)", "id..desc", "*"] {
            let error = script
                .render(&params(&[("sort", value)]), None, false)
                .unwrap_err();
            assert_eq!(error.code, "PGRSTX02", "value {value} must be refused");
        }
    }

    #[test]
    fn limit_renders_offset_and_fetch() {
        let query = render(
            "SELECT * FROM t {{limit:page,size}}",
            &[("page", "3"), ("size", "20")],
            Some(100),
        );
        assert_eq!(
            query.sql,
            "SELECT * FROM t OFFSET 40 ROWS FETCH NEXT 20 ROWS ONLY"
        );

        // No parameters: the first page of the default size.
        let query = render("SELECT * FROM t {{limit:page,size}}", &[], None);
        assert_eq!(
            query.sql,
            "SELECT * FROM t OFFSET 0 ROWS FETCH NEXT 50 ROWS ONLY"
        );
    }

    #[test]
    fn limit_rejects_bad_pages_and_oversized_pages() {
        let script = compile("reports", "sample", "SELECT * FROM t {{limit:page,size}}").unwrap();
        for (pairs, max_rows) in [
            (vec![("page", "abc")], None),
            (vec![("size", "0")], None),
            (vec![("size", "500")], Some(100)),
        ] {
            let error = script.render(&params(&pairs), max_rows, false).unwrap_err();
            assert_eq!(error.code, "PGRSTX02");
        }
    }

    #[test]
    fn unpaged_scripts_are_capped_by_an_outer_fetch() {
        let query = render("SELECT * FROM t", &[], Some(5));
        assert_eq!(
            query.sql,
            "SELECT * FROM (\nSELECT * FROM t\n) \"OREST_QUERY\" FETCH NEXT 5 ROWS ONLY"
        );

        // A paginating script bounds itself; wrapping it would truncate rows the
        // author asked for.
        let query = render("SELECT * FROM t {{limit:page,size}}", &[], Some(5));
        assert_eq!(
            query.sql,
            "SELECT * FROM t OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY"
        );
    }

    #[test]
    fn legacy_servers_page_scripts_with_rownum() {
        let script = compile("reports", "sample", "SELECT * FROM t {{limit:page,size}}").unwrap();
        let query = script
            .render(&params(&[("page", "2"), ("size", "20")]), Some(100), true)
            .unwrap();
        // No inline `OFFSET`/`FETCH`: the whole statement is numbered instead.
        assert!(!query.sql.contains("OFFSET"), "{}", query.sql);
        assert!(
            query.sql.contains(
                "ROWNUM AS \"OREST_RN\" FROM (\nSELECT * FROM t \n) orest_i WHERE ROWNUM <= 40"
            ),
            "{}",
            query.sql
        );
        assert!(query.sql.contains("WHERE ROWNUM <= 40"), "{}", query.sql);
        assert!(
            query.sql.contains("WHERE \"OREST_RN\" > 20"),
            "{}",
            query.sql
        );

        // The outer cap uses the same window on a legacy server.
        let script = compile("reports", "sample", "SELECT * FROM t").unwrap();
        let query = script.render(&params(&[]), Some(5), true).unwrap();
        assert!(!query.sql.contains("FETCH"), "{}", query.sql);
        assert!(
            query.sql.contains("WHERE \"OREST_RN\" <= 5"),
            "{}",
            query.sql
        );
    }

    #[test]
    fn unsupported_helpers_are_rejected() {
        for source in [
            "SELECT {{.title}} FROM t",
            "SELECT {{title}} FROM t",
            "SELECT {{bind}} FROM t",
            "SELECT {{bind:}} FROM t",
        ] {
            let error = compile("reports", "sample", source).unwrap_err();
            assert_eq!(error.code, "PGRSTX02", "source {source} must be refused");
        }
    }

    #[test]
    fn only_a_single_select_or_with_is_accepted() {
        for source in [
            "DELETE FROM t",
            "BEGIN NULL; END;",
            "SELECT 1 FROM dual; DELETE FROM t",
            "SELECT 1 FROM dual; SELECT 2 FROM dual",
            "  -- only a comment\n",
        ] {
            let error = compile("reports", "sample", source).unwrap_err();
            assert_eq!(error.code, "PGRSTX02", "source {source} must be refused");
        }

        // A trailing semicolon and a WITH were accepted above.
        assert!(
            compile(
                "reports",
                "sample",
                "WITH x AS (SELECT 1 FROM dual) SELECT * FROM x"
            )
            .is_ok()
        );
        let query = render("SELECT 1 FROM dual;", &[], None);
        assert_eq!(query.sql, "SELECT 1 FROM dual");
    }

    #[test]
    fn semicolons_inside_literals_and_comments_are_not_statements() {
        assert!(
            compile(
                "reports",
                "sample",
                "SELECT ';' AS \"pgrst_json\" FROM dual -- trailing; comment"
            )
            .is_ok()
        );
    }

    #[test]
    fn a_bind_list_is_capped() {
        let script = compile(
            "reports",
            "sample",
            "SELECT * FROM t WHERE id IN {{bindList:ids}}",
        )
        .unwrap();
        // Exactly at the limit still renders; one more value is refused.
        let pairs: Vec<(String, Option<String>)> = (0..MAX_BINDS)
            .map(|index| ("ids".to_string(), Some(index.to_string())))
            .collect();
        assert!(
            script.render(&pairs, None, false).is_ok(),
            "the limit itself must pass"
        );
        let pairs: Vec<(String, Option<String>)> = (0..=MAX_BINDS)
            .map(|index| ("ids".to_string(), Some(index.to_string())))
            .collect();
        let error = script.render(&pairs, None, false).unwrap_err();
        assert_eq!(error.code, "PGRSTX02");
    }

    #[test]
    fn restrict_without_a_jwt_secret_disables_the_whole_feature() {
        let base =
            std::env::temp_dir().join(format!("orest-queries-restrict-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let path = base.to_string_lossy().replace('\\', "/");

        let config = crate::config::AppConfig::from_toml(&format!(
            "[db.main]\nuri = \"oracle://u:p@h:1521/s\"\n[queries]\npath = \"{path}\"\nrestrict = true\n"
        ))
        .unwrap();
        assert!(
            !Queries::load(&config.queries, config.auth.jwt_secret.as_deref()).is_enabled(),
            "a requested ACL without its secret must fail closed"
        );

        let config = crate::config::AppConfig::from_toml(&format!(
            "[db.main]\nuri = \"oracle://u:p@h:1521/s\"\n[jwt]\nsecret = \"s\"\n[queries]\npath = \"{path}\"\nrestrict = true\n"
        ))
        .unwrap();
        assert!(Queries::load(&config.queries, config.auth.jwt_secret.as_deref()).is_enabled());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restricting_switches_the_acl_to_default_deny() {
        let mut queries = Queries::disabled();
        queries.enabled = true;
        queries.restrict = false;
        assert!(queries.allowed("reports", "active"));

        queries.restrict = true;
        assert!(!queries.allowed("reports", "active"));

        queries.rules = vec![
            ScriptRule {
                location: "reports".to_string(),
                name: "active".to_string(),
            },
            ScriptRule {
                location: "ops".to_string(),
                name: "*".to_string(),
            },
        ];
        assert!(queries.allowed("reports", "active"));
        assert!(!queries.allowed("reports", "other"));
        assert!(queries.allowed("ops", "anything"));
        assert!(!queries.allowed("other", "active"));
    }

    #[test]
    fn unsafe_segments_are_refused() {
        for value in ["..", ".", "a/b", "a\\b", "", "with space"] {
            assert!(!is_safe_segment(value), "segment {value} must be refused");
        }
        assert!(is_safe_segment("reports"));
        assert!(is_safe_segment("active_v2.1"));
    }
}
