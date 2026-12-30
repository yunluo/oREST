//! Error model.
//!
//! The wire format, the error codes and the HTTP status mapping mirror
//! PostgREST (see `src/library/PostgREST/Error.hs` in the reference sources).
//! Everything PostgREST reports as a `PGRSTxxx` code is reported here with the
//! same code, so that existing clients keep working. Database errors are
//! reported with the Oracle error code (for example `ORA-00001`) instead of a
//! PostgreSQL SQLSTATE.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// `verbose-errors` is process-level configuration, so the renderer reads it
/// from a global set at startup and refreshed on every reload. Defaults to
/// verbose, matching `AppConfig::default()` and PostgREST's default.
static VERBOSE_ERRORS: AtomicBool = AtomicBool::new(true);

pub fn set_verbose_errors(verbose: bool) {
    VERBOSE_ERRORS.store(verbose, Ordering::Relaxed);
}

pub fn verbose_errors() -> Verbosity {
    if VERBOSE_ERRORS.load(Ordering::Relaxed) {
        Verbosity::Verbose
    } else {
        Verbosity::Minimal
    }
}

/// `details`/`hint` are only rendered in verbose mode, which is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verbosity {
    Verbose,
    Minimal,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{code}: {message}")]
pub struct ApiError {
    pub status: StatusCode,
    pub code: Cow<'static, str>,
    pub message: String,
    pub details: Option<Value>,
    pub hint: Option<Value>,
    /// `WWW-Authenticate` value, set for JWT related errors.
    pub www_authenticate: Option<String>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: Cow::Borrowed(code),
            message: message.into(),
            details: None,
            hint: None,
            www_authenticate: None,
        }
    }

    pub fn with_www_authenticate(mut self, value: impl Into<String>) -> Self {
        self.www_authenticate = Some(value.into());
        self
    }

    pub fn with_details(mut self, details: impl Into<Value>) -> Self {
        self.details = Some(details.into());
        self
    }

    pub fn with_hint(mut self, hint: impl Into<Value>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// PGRST100 - failed to parse a query string parameter.
    pub fn query_param(message: impl Into<String>, details: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "PGRST100", message).with_details(details.into())
    }

    /// PGRST102 - invalid request body.
    pub fn invalid_body(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "PGRST102", message)
    }

    /// PGRST103 - range not satisfiable.
    pub fn invalid_range(details: impl Into<String>) -> Self {
        Self::new(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "PGRST103",
            "Requested range not satisfiable",
        )
        .with_details(details.into())
    }

    /// PGRST105 - filters do not match the primary key of the resource.
    pub fn invalid_filters() -> Self {
        Self::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "PGRST105",
            "Filters must include all and only primary key columns with 'eq' operators",
        )
    }

    /// PGRST106 - the schema is not exposed by the server.
    pub fn unacceptable_schema(schema: &str, exposed: &[String]) -> Self {
        Self::new(
            StatusCode::NOT_ACCEPTABLE,
            "PGRST106",
            format!("Invalid schema: {schema}"),
        )
        .with_hint(format!(
            "Only the following schemas are exposed: {}",
            exposed.join(", ")
        ))
    }

    /// PGRST107 - no acceptable media type could be produced.
    pub fn media_type_error(candidates: &[String]) -> Self {
        Self::new(
            StatusCode::NOT_ACCEPTABLE,
            "PGRST107",
            format!(
                "None of these media types are available: {}",
                candidates.join(", ")
            ),
        )
    }

    /// PGRST108 - filter/order on a resource that is not embedded in the request.
    pub fn not_embedded(resource: &str, alias: Option<(&str, &str)>) -> Self {
        let err = Self::new(
            StatusCode::BAD_REQUEST,
            "PGRST108",
            format!("'{resource}' is not an embedded resource in this request"),
        );
        match alias {
            None => err.with_hint(format!(
                "Verify that '{resource}' is included in the 'select' query parameter."
            )),
            Some((name, alias)) => err
                .with_details("Target names are not allowed in filters if they have an alias")
                .with_hint(format!(
                    "Change '{name}' to '{alias}' in filters, orders or limits."
                )),
        }
    }

    /// PGRST116 - the result could not be coerced to a single object.
    pub fn singularity(rows: usize) -> Self {
        Self::new(
            StatusCode::NOT_ACCEPTABLE,
            "PGRST116",
            "Cannot coerce the result to a single JSON object",
        )
        .with_details(format!("The result contains {rows} rows"))
    }

    /// PGRST117 - method not supported for the endpoint.
    pub fn unsupported_method(method: &str) -> Self {
        Self::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "PGRST117",
            format!("Unsupported HTTP method: {method}"),
        )
    }

    /// PGRST123 - aggregate functions are disabled.
    pub fn aggregates_not_allowed() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "PGRST123",
            "Use of aggregate functions is not allowed",
        )
    }

    /// PGRST124 - more rows were affected than `Prefer: max-affected` allows.
    pub fn max_affected_exceeded(rows: u64) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "PGRST124",
            "Query result exceeds max-affected preference constraint",
        )
        .with_details(format!("The query affects {rows} rows"))
    }

    /// PGRST125 - resource path cannot be matched.
    pub fn invalid_resource_path() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "PGRST125",
            "Invalid path specified in request URL",
        )
    }

    /// PGRST127 - a PostgREST feature that is not implemented (yet) by orest.
    pub fn not_implemented(details: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "PGRST127",
            "Feature not implemented",
        )
        .with_details(details.into())
    }

    /// PGRST126 - the root OpenAPI endpoint is disabled.
    pub fn openapi_disabled() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "PGRST126",
            "Root endpoint metadata is disabled",
        )
    }

    /// PGRST200 - no foreign key relationship between two resources.
    pub fn no_relationship(parent: &str, child: &str, hint: Option<&str>, schema: &str) -> Self {
        let hint_part = hint
            .map(|h| format!(" using the hint '{h}'"))
            .unwrap_or_default();
        Self::new(
            StatusCode::BAD_REQUEST,
            "PGRST200",
            format!(
                "Could not find a relationship between '{parent}' and '{child}' in the schema cache"
            ),
        )
        .with_details(format!(
            "Searched for a foreign key relationship between '{parent}' and '{child}'{hint_part} in the schema '{schema}', but no matches were found."
        ))
    }

    /// PGRST201 - more than one relationship is usable for an embedding.
    pub fn ambiguous_relationship(parent: &str, child: &str, relations: Value) -> Self {
        Self::new(
            StatusCode::MULTIPLE_CHOICES,
            "PGRST201",
            format!(
                "Could not embed because more than one relationship was found for '{parent}' and '{child}'"
            ),
        )
        .with_details(relations)
        .with_hint(format!(
            "Try changing '{child}' to one of the following: find the desired relationship in the 'details' key."
        ))
    }

    /// PGRST202 - the requested routine is not in the schema cache.
    pub fn no_rpc(schema: &str, routine: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "PGRST202",
            format!("Could not find the function {schema}.{routine} in the schema cache"),
        )
        .with_details(format!(
            "Searched for the function {schema}.{routine}, but no matches were found in the schema cache."
        ))
    }

    /// PGRST204 - unknown column.
    pub fn column_not_found(relation: &str, column: &str) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "PGRST204",
            format!("Could not find the '{column}' column of '{relation}' in the schema cache"),
        )
    }

    /// PGRST205 - unknown table/view.
    pub fn table_not_found(schema: &str, relation: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "PGRST205",
            format!("Could not find the table '{schema}.{relation}' in the schema cache"),
        )
    }

    /// PGRST002 - the schema cache could not be loaded.
    pub fn schema_cache_unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "PGRST002",
            "Could not query the database for the schema cache. Retrying.",
        )
    }

    /// PGRST003 - no connection could be acquired from the connection pool.
    pub fn connection_pool_timeout() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "PGRST003",
            "Timed out acquiring connection from connection pool",
        )
    }

    /// PGRSTX01 - the query script is not in the queries directory.
    pub fn script_not_found(location: &str, name: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "PGRSTX01",
            format!("Could not find the query script '{location}/{name}'"),
        )
        .with_hint("Read scripts live in queries/<location>/<name>.read.sql and are addressed as /_QUERIES/<location>/<name>.")
    }

    /// PGRSTX02 - the script could not be read, compiled or rendered for this
    /// request (missing or malformed parameter, invalid identifier, ...).
    pub fn script_invalid(message: impl Into<String>, details: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "PGRSTX02", message)
            .with_details(Value::String(details.into()))
    }

    /// PGRSTX03 - the script exists but `queries-scripts` does not allow it.
    pub fn script_forbidden(location: &str, name: &str) -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "PGRSTX03",
            format!("Query script '{location}/{name}' is not permitted"),
        )
        .with_hint("Add it to queries-scripts or turn queries-restrict off.")
    }

    /// PGRSTX04 - `/_reload` was called without the configured token.
    pub fn reload_forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, "PGRSTX04", "Reload is not permitted")
            .with_hint("Send the server-reload-token in the X-OREST-Reload-Token header.")
    }

    /// PGRSTX05 - a reload could not build the next generation; the previous
    /// one keeps serving.
    pub fn reload_failed(details: impl Into<Value>) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "PGRSTX05",
            "Could not reload the configuration",
        )
        .with_details(details.into())
        .with_hint("The previous generation is still serving; fix the cause and reload again.")
    }

    /// PGRST300/PGRST301/PGRST302/PGRST303/PGRST304 - JWT handling.
    pub fn jwt(code: &'static str, message: impl Into<String>, status: StatusCode) -> Self {
        Self::new(status, code, message)
    }

    /// Maps a database error to the PostgREST-like status/behaviour.
    ///
    /// A driver error without an Oracle error code is not caused by the request
    /// (broken transport, protocol failure, scheme mismatch), so it is reported
    /// as a server error rather than a 400.
    pub fn from_db(
        ora_code: Option<&str>,
        message: impl Into<String>,
        details: Option<String>,
    ) -> Self {
        let message = message.into();
        let status = ora_code
            .map(status_for_ora)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let code = ora_code.unwrap_or("PGRSTX00").to_string();
        let mut err = Self::new(status, "PGRSTX00", message.clone());
        err.code = Cow::Owned(code);
        if let Some(details) = details {
            err.details = Some(Value::String(details));
        }
        err
    }

    pub fn to_payload(&self, verbosity: Verbosity) -> Value {
        match verbosity {
            Verbosity::Verbose => json!({
                "code": self.code,
                "message": self.message,
                "details": self.details.clone(),
                "hint": self.hint.clone(),
            }),
            Verbosity::Minimal => json!({
                "code": self.code,
                "message": self.message,
            }),
        }
    }

    pub fn render(self, verbosity: Verbosity) -> Response {
        let payload = self.to_payload(verbosity);
        let body = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
        let len = body.len();
        let proxy_status = format!("orest; error={}", self.code);
        let mut response = Response::new(axum::body::Body::from(body));
        *response.status_mut() = self.status;
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        if let Ok(value) = HeaderValue::from_str(&len.to_string()) {
            headers.insert(header::CONTENT_LENGTH, value);
        }
        if let Ok(value) = HeaderValue::from_str(&proxy_status) {
            headers.insert("Proxy-Status", value);
        }
        if let Some(www_authenticate) = self.www_authenticate {
            if let Ok(value) = HeaderValue::from_str(&www_authenticate) {
                headers.insert(header::WWW_AUTHENTICATE, value);
            }
        }
        response
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.render(verbose_errors())
    }
}

/// Oracle error code to HTTP status, mirroring the PostgreSQL SQLSTATE rules of
/// PostgREST (`Error.hs` `mapSQLtoHTTP`).
pub fn status_for_ora(code: &str) -> StatusCode {
    match code {
        // unique constraint violated
        "ORA-00001" => StatusCode::CONFLICT,
        // integrity constraint violated - child/parent key not found
        "ORA-02291" | "ORA-02292" => StatusCode::CONFLICT,
        // table or view does not exist
        "ORA-00942" => StatusCode::NOT_FOUND,
        // object does not exist / invalid identifier
        "ORA-00904" => StatusCode::BAD_REQUEST,
        // insufficient privileges
        "ORA-01031" => StatusCode::FORBIDDEN,
        // invalid role specification / invalid grantor
        "ORA-01924" | "ORA-01045" => StatusCode::FORBIDDEN,
        // read-only database
        "ORA-16000" => StatusCode::METHOD_NOT_ALLOWED,
        // connection level failures -> retryable
        "ORA-01034" | "ORA-03113" | "ORA-03114" | "ORA-03135" | "ORA-12514" | "ORA-12541"
        | "ORA-12170" => StatusCode::SERVICE_UNAVAILABLE,
        // conversion / value errors are client errors
        "ORA-01722" | "ORA-01843" | "ORA-01858" | "ORA-01861" | "ORA-12899" | "ORA-06502"
        | "ORA-01438" => StatusCode::BAD_REQUEST,
        // check constraint violated, not-null violated
        "ORA-02290" | "ORA-01400" => StatusCode::BAD_REQUEST,
        _ => StatusCode::BAD_REQUEST,
    }
}

/// Extracts `ORA-xxxxx` from a driver error message, if any.
pub fn ora_code(message: &str) -> Option<String> {
    let start = message.find("ORA-")?;
    let digits: String = message[start + 4..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        Some(format!("ORA-{digits}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_is_postgrest_shaped() {
        let err = ApiError::table_not_found("api", "todos");
        let payload = err.to_payload(Verbosity::Verbose);
        assert_eq!(payload["code"], "PGRST205");
        assert_eq!(payload["details"], Value::Null);
        assert_eq!(payload["hint"], Value::Null);
    }

    #[test]
    fn minimal_payload_drops_details() {
        let err = ApiError::singularity(3);
        let payload = err.to_payload(Verbosity::Minimal);
        assert!(payload.get("details").is_none());
        assert_eq!(
            payload["message"],
            "Cannot coerce the result to a single JSON object"
        );
    }

    #[test]
    fn ora_codes_are_extracted() {
        assert_eq!(
            ora_code("ORA-00001: unique constraint (API.PK) violated"),
            Some("ORA-00001".to_string())
        );
        assert_eq!(ora_code("something else"), None);
    }

    #[test]
    fn ora_status_mapping() {
        assert_eq!(status_for_ora("ORA-00001"), StatusCode::CONFLICT);
        assert_eq!(status_for_ora("ORA-00942"), StatusCode::NOT_FOUND);
        assert_eq!(status_for_ora("ORA-12541"), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn driver_errors_without_an_oracle_code_are_server_errors() {
        let error = ApiError::from_db(None, "connection reset by peer", None);
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.code, "PGRSTX00");
    }

    #[test]
    fn a_missing_connection_is_a_retryable_pgrst003() {
        let timeout = ApiError::connection_pool_timeout();
        assert_eq!(timeout.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(timeout.code, "PGRST003");
    }
}
