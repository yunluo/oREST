//! Oracle driver integration (`oracledb`, pure Rust, no Oracle Client).
//!
//! Only compiled with the `oracle` feature. The driver is blocking, so every
//! unit of work runs on [`tokio::task::spawn_blocking`] with one pooled
//! connection; [`OracleDatabase::with_session`] also makes sure the session is
//! rolled back on failure and reset before the connection returns to the pool.
//!
//! ## Driver facts this module relies on
//!
//! * Binds are passed as `&[&dyn ToDbValue]`; [`PreparedBinds`] keeps the owned
//!   values alive and hands out the trait objects.
//! * A `CLOB` column is fetched as a Rust `String` by default (no
//!   `fetch_lobs()`), which is what `JSON_OBJECT(... RETURNING CLOB)` needs. A
//!   `Lob` fallback is kept in [`json_value`] in case the server returns a
//!   locator anyway.
//! * `SET ROLE` is not SQL, so roles go through `DBMS_SESSION.SET_ROLE`
//!   (see [`crate::db::session`]).
//! * `Connection::set_call_timeout` implements `statement_timeout`.

use std::io::Read as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use oracledb::{Connection, Pool, PoolConfig, ToDbValue};
use tokio::sync::RwLock;

use crate::config::{AppConfig, DbConfig, IdentifierCase};
use crate::db::session;
use crate::db::{Database, DbJob, DbSession, QueryOutcome};
use crate::error::{ApiError, ora_code};
use crate::schema::SchemaCache;
use crate::schema::load;
use crate::sql::{BindValue, SqlQuery};

/// How long the background task waits before retrying the schema cache load.
const SCHEMA_RETRY_INTERVAL: Duration = Duration::from_secs(5);

pub struct OracleDatabase {
    pool: Arc<Pool>,
    default_schema: String,
    statement_timeout_ms: Option<u64>,
    /// Whether `DBMS_SESSION.SET_CONTEXT` is used, which decides if the session
    /// reset has to clear the `OREST` namespace as well.
    jwt_context: bool,
    /// Connections that were discarded instead of being returned to the pool
    /// (see [`OracleSession::discard`]). Each one permanently occupies a pool
    /// slot, so once they reach `max_connections` no session can be acquired
    /// any more and requests fail fast instead of blocking for ever.
    discarded: Arc<AtomicUsize>,
    max_connections: usize,
}

impl OracleDatabase {
    pub fn connect(config: &DbConfig) -> Result<Self, ApiError> {
        let pool_config = PoolConfig::default()
            .set_credentials(&config.user, &config.password)
            .set_connect_string(&config.connect_string)
            .map_err(|error| {
                ApiError::schema_cache_unavailable()
                    .with_details(format!("invalid connect string: {error}"))
            })?
            .set_min_connections(config.pool_min as usize)
            .set_max_connections(config.pool_size as usize)
            .set_ping_interval(Some(Duration::from_secs(60)));
        let pool = oracledb::create_pool(pool_config).map_err(driver_error)?;
        Ok(Self {
            pool: Arc::new(pool),
            default_schema: config.schemas.first().cloned().unwrap_or_default(),
            statement_timeout_ms: config.statement_timeout_ms,
            jwt_context: config.jwt_context,
            discarded: Arc::new(AtomicUsize::new(0)),
            max_connections: config.pool_size as usize,
        })
    }

    /// Runs `work` on a pooled session, never leaking session state.
    ///
    /// The connection goes back to the pool only when the work finished, the
    /// transaction was rolled back (when the work failed) and the session was
    /// reset. Anything else - a failed reset, a failed rollback, a panic inside
    /// `work` - means the role, `CURRENT_SCHEMA` or the `OREST` context of this
    /// request may still be on the session, so the connection is discarded
    /// instead of being handed to the next request.
    pub async fn with_session<T, F>(&self, work: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(&mut OracleSession) -> Result<T, ApiError> + Send + 'static,
    {
        let pool = self.pool.clone();
        let default_schema = self.default_schema.clone();
        let statement_timeout_ms = self.statement_timeout_ms;
        let jwt_context = self.jwt_context;
        let discarded = self.discarded.clone();
        let max_connections = self.max_connections;
        let task = tokio::task::spawn_blocking(move || {
            // A discarded connection keeps its pool slot busy for good and
            // `Pool::acquire` waits without a timeout once the pool is
            // exhausted, so fail fast instead of hanging the request.
            if discarded.load(Ordering::Relaxed) >= max_connections {
                return Err(ApiError::connection_pool_exhausted(max_connections));
            }
            let connection = pool.acquire().map_err(|error| {
                // No connection from the pool: the database is unreachable or
                // the pool is closed. Both are retryable 503s (PGRST003).
                ApiError::connection_pool_timeout().with_details(error.to_string())
            })?;
            let mut session = OracleSession::new(connection, default_schema, jwt_context);
            let guarded = run_guarded(&mut session, |session| {
                if let Some(millis) = statement_timeout_ms {
                    session.set_statement_timeout(millis)?;
                }
                // Pinned once per request, before the request's first statement,
                // so a possible implicit commit of `ALTER SESSION` stays outside
                // the request transaction.
                session.set_nls_formats()?;
                work(session)
            });
            if !guarded.reusable {
                session.discard();
                discarded.fetch_add(1, Ordering::Relaxed);
            }
            guarded.result
        });
        task.await.map_err(|error| {
            ApiError::from_db(None, format!("the database worker failed: {error}"), None)
        })?
    }
}

#[async_trait]
impl Database for OracleDatabase {
    async fn run(&self, job: DbJob) -> Result<QueryOutcome, ApiError> {
        self.with_session(move |session| job(session)).await
    }
}

/// What happens to the connection once the request is over.
struct Guarded<T> {
    /// The outcome handed back to the HTTP layer.
    result: Result<T, ApiError>,
    /// Whether the session state was restored, i.e. the connection may serve
    /// another request. `false` means the caller has to discard it.
    reusable: bool,
}

/// The two session operations the cleanup policy needs.
trait SessionState {
    fn rollback(&mut self) -> Result<(), ApiError>;
    fn reset(&mut self) -> Result<(), ApiError>;
}

impl SessionState for OracleSession {
    fn rollback(&mut self) -> Result<(), ApiError> {
        DbSession::rollback(self)
    }

    fn reset(&mut self) -> Result<(), ApiError> {
        OracleSession::reset(self)
    }
}

/// Runs the request and decides whether the connection can go back to the pool.
///
/// The session is only reusable when the work returned and the session was
/// restored. A panic or a failed rollback/reset makes it unsafe to reuse: the
/// open transaction, the role, the current schema or the `OREST` context may
/// belong to this request.
fn run_guarded<S, T>(
    session: &mut S,
    work: impl FnOnce(&mut S) -> Result<T, ApiError>,
) -> Guarded<T>
where
    S: SessionState,
{
    // A panic in the worker would otherwise unwind through the driver and skip
    // the cleanup below, returning an untouched connection to the pool.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(session))) {
        Ok(result) => match result {
            Ok(value) => match session.reset() {
                Ok(()) => Guarded {
                    result: Ok(value),
                    reusable: true,
                },
                Err(error) => {
                    // The request itself succeeded, so its response is valid;
                    // only the session of the next request would be, which is
                    // why the connection is discarded.
                    tracing::error!(
                        %error,
                        "the database session could not be reset; discarding the connection"
                    );
                    Guarded {
                        result: Ok(value),
                        reusable: false,
                    }
                }
            },
            Err(error) => {
                if let Err(rollback_error) = session.rollback() {
                    tracing::error!(
                        %rollback_error,
                        "the transaction could not be rolled back; discarding the connection"
                    );
                    return Guarded {
                        result: Err(error),
                        reusable: false,
                    };
                }
                match session.reset() {
                    Ok(()) => Guarded {
                        result: Err(error),
                        reusable: true,
                    },
                    Err(reset_error) => {
                        tracing::error!(
                            %reset_error,
                            "the database session could not be reset; discarding the connection"
                        );
                        Guarded {
                            result: Err(error),
                            reusable: false,
                        }
                    }
                }
            }
        },
        Err(payload) => {
            let message = panic_message(payload.as_ref());
            tracing::error!(panic = %message, "the database worker panicked");
            Guarded {
                result: Err(ApiError::from_db(
                    None,
                    format!("the database worker panicked: {message}"),
                    None,
                )),
                reusable: false,
            }
        }
    }
}

/// Best-effort text of a panic payload.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

/// One pooled connection plus the session state orest sets on it.
pub struct OracleSession {
    connection: Connection,
    default_schema: String,
    jwt_context: bool,
}

impl OracleSession {
    pub fn new(connection: Connection, default_schema: String, jwt_context: bool) -> Self {
        Self {
            connection,
            default_schema,
            jwt_context,
        }
    }

    fn run(&mut self, query: &SqlQuery) -> Result<u64, ApiError> {
        let binds = PreparedBinds::new(&query.binds);
        let result = self
            .connection
            .execute(&query.sql, &binds.as_refs())
            .map_err(driver_error)?;
        Ok(result.rows_affected())
    }

    /// Restores role, context and current schema before the session is reused.
    fn reset(&mut self) -> Result<(), ApiError> {
        let mut first_error = None;
        for statement in session::reset(&self.default_schema, self.jwt_context)? {
            if let Err(error) = self.run(&statement) {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Pins the date and timestamp formats of the session to ISO-8601, so that
    /// text binds compare correctly against `DATE`/`TIMESTAMP` columns.
    fn set_nls_formats(&mut self) -> Result<(), ApiError> {
        for statement in session::nls_formats() {
            self.run(&statement)?;
        }
        Ok(())
    }

    /// Takes the connection out of circulation instead of returning it to the
    /// pool.
    ///
    /// `oracledb` 26.0.0-beta.7 has no "destroy this pooled connection" API:
    /// `Connection::close()` and the `Drop` implementation both hand the
    /// connection back to the pool, which only drops it when the *transport* is
    /// known to be broken. A healthy session that still carries the role or the
    /// context of the request that just failed would be reused, so the
    /// connection object is leaked on purpose: its pool slot stays busy for
    /// good, which is the fail-close behaviour (one connection less, never the
    /// previous user's privileges).
    fn discard(self) {
        std::mem::forget(self.connection);
    }
}

impl DbSession for OracleSession {
    fn fetch(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError> {
        let binds = PreparedBinds::new(&query.binds);
        let cursor = self
            .connection
            .query(&query.sql, &binds.as_refs())
            .map_err(driver_error)?;

        let columns = cursor.columns();
        let json_index = columns
            .iter()
            .position(|column| column.name().eq_ignore_ascii_case("pgrst_json"))
            .ok_or_else(|| {
                ApiError::from_db(
                    None,
                    "the statement did not return a pgrst_json column",
                    None,
                )
            })?;
        let total_index = columns
            .iter()
            .position(|column| column.name().eq_ignore_ascii_case("pgrst_total"));

        let mut rows = Vec::new();
        let mut total = None;
        for row in cursor {
            let row = row.map_err(driver_error)?;
            rows.push(json_value(&row, json_index)?);
            if total.is_none() {
                total = match total_index {
                    Some(index) => row.get::<Option<i64>>(index).map_err(driver_error)?,
                    None => None,
                };
            }
        }
        Ok(QueryOutcome {
            rows,
            total,
            affected: None,
        })
    }

    fn execute(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError> {
        let affected = self.run(query)?;
        Ok(QueryOutcome {
            rows: Vec::new(),
            total: None,
            affected: Some(affected),
        })
    }

    fn begin(&mut self) -> Result<(), ApiError> {
        // Oracle starts a transaction with the first statement; there is no
        // `BEGIN TRANSACTION`.
        Ok(())
    }

    fn commit(&mut self) -> Result<(), ApiError> {
        self.connection.commit().map_err(driver_error)
    }

    fn rollback(&mut self) -> Result<(), ApiError> {
        self.connection.rollback().map_err(driver_error)
    }

    fn set_role(&mut self, role: Option<&str>) -> Result<(), ApiError> {
        let query = session::set_role(role)?;
        self.run(&query)?;
        Ok(())
    }

    fn set_current_schema(&mut self, schema: &str) -> Result<(), ApiError> {
        let query = session::set_current_schema(schema)?;
        self.run(&query)?;
        Ok(())
    }

    fn set_context(&mut self, key: &str, value: &str) -> Result<(), ApiError> {
        let query = session::set_context(key, value);
        self.run(&query)?;
        Ok(())
    }

    fn set_statement_timeout(&mut self, millis: u64) -> Result<(), ApiError> {
        self.connection
            .set_call_timeout(Some(Duration::from_millis(millis)))
            .map_err(driver_error)
    }
}

/// Owns the bind values so that `&[&dyn ToDbValue]` can borrow from them.
///
/// `NULL` is bound as a `VARCHAR2` null; Oracle coerces it to the column type
/// of the comparison. `BindValue::Number` becomes a `NUMBER` bind when it fits
/// an `i64` and stays text otherwise (keeping full decimal precision).
pub struct PreparedBinds(Vec<Prepared>);

enum Prepared {
    Text(Option<String>),
    Number(Option<i64>),
    Bool(Option<bool>),
    Bytes(Option<Vec<u8>>),
}

impl Prepared {
    fn as_db_value(&self) -> &dyn ToDbValue {
        match self {
            Prepared::Text(value) => value,
            Prepared::Number(value) => value,
            Prepared::Bool(value) => value,
            Prepared::Bytes(value) => value,
        }
    }
}

impl PreparedBinds {
    pub fn new(binds: &[BindValue]) -> Self {
        Self(
            binds
                .iter()
                .map(|bind| match bind {
                    BindValue::Null => Prepared::Text(None),
                    BindValue::Text(value) => Prepared::Text(Some(value.clone())),
                    BindValue::Number(value) => match value.parse::<i64>() {
                        Ok(number) => Prepared::Number(Some(number)),
                        Err(_) => Prepared::Text(Some(value.clone())),
                    },
                    BindValue::Bool(value) => Prepared::Bool(Some(*value)),
                    BindValue::Bytes(value) => Prepared::Bytes(Some(value.clone())),
                })
                .collect(),
        )
    }

    pub fn as_refs(&self) -> Vec<&dyn ToDbValue> {
        self.0.iter().map(Prepared::as_db_value).collect()
    }
}

/// Reads a JSON document from a column. The driver fetches `CLOB` columns as
/// `String`; a locator is still handled because that behaviour is configurable.
fn json_value(row: &oracledb::Row, index: usize) -> Result<String, ApiError> {
    match row.get::<String>(index) {
        Ok(value) => Ok(value),
        Err(string_error) => match row.get::<oracledb::Lob>(index) {
            Ok(mut lob) => {
                let mut buffer = Vec::new();
                lob.read_to_end(&mut buffer)
                    .map_err(|error| ApiError::from_db(None, error.to_string(), None))?;
                String::from_utf8(buffer)
                    .map_err(|error| ApiError::from_db(None, error.to_string(), None))
            }
            Err(_) => Err(driver_error(string_error)),
        },
    }
}

/// Maps a driver error to the PostgREST-shaped error model, keeping the `ORA`
/// code so clients can tell constraint violations from connection failures.
pub fn driver_error(error: oracledb::Error) -> ApiError {
    let message = error.to_string();
    let code =
        ora_code(&message).or_else(|| error.db_error_code().map(|code| format!("ORA-{code:05}")));
    ApiError::from_db(code.as_deref(), message, None)
}

/// Creates the pool and loads the schema cache, retrying in the background when
/// the database is not reachable yet (PostgREST keeps serving 503 until the
/// cache can be loaded).
pub async fn start(
    config: &AppConfig,
    schema: Arc<RwLock<SchemaCache>>,
    loaded: Arc<AtomicBool>,
) -> Result<Arc<dyn Database>, ApiError> {
    let database = Arc::new(OracleDatabase::connect(&config.db)?);
    let schemas = config.db.schemas.clone();
    let identifier_case = config.db.identifier_case;
    match load_schema(&database, &schemas, identifier_case).await {
        Ok(cache) => {
            tracing::info!(
                relations = cache.relations().count(),
                routines = cache.routines().count(),
                "schema cache loaded"
            );
            *schema.write().await = cache;
            loaded.store(true, Ordering::Relaxed);
        }
        Err(error) => {
            tracing::error!(%error, "could not load the schema cache; retrying in the background");
            spawn_retry(database.clone(), schemas, identifier_case, schema, loaded);
        }
    }
    Ok(database)
}

async fn load_schema(
    database: &Arc<OracleDatabase>,
    schemas: &[String],
    identifier_case: IdentifierCase,
) -> Result<SchemaCache, ApiError> {
    let schemas = schemas.to_vec();
    database
        .with_session(move |session| load::load(session, &schemas, identifier_case))
        .await
}

fn spawn_retry(
    database: Arc<OracleDatabase>,
    schemas: Vec<String>,
    identifier_case: IdentifierCase,
    schema: Arc<RwLock<SchemaCache>>,
    loaded: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SCHEMA_RETRY_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            match load_schema(&database, &schemas, identifier_case).await {
                Ok(cache) => {
                    tracing::info!(
                        relations = cache.relations().count(),
                        "schema cache loaded after retrying"
                    );
                    *schema.write().await = cache;
                    loaded.store(true, Ordering::Relaxed);
                    break;
                }
                Err(error) => {
                    tracing::warn!(%error, "the schema cache still cannot be loaded");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_are_typed_and_alive() {
        let binds = PreparedBinds::new(&[
            BindValue::Null,
            BindValue::Text("abc".to_string()),
            BindValue::Number("42".to_string()),
            BindValue::Number("1.5".to_string()),
            BindValue::Bool(true),
            BindValue::Bytes(vec![1, 2, 3]),
        ]);
        let refs = binds.as_refs();
        assert_eq!(refs.len(), 6);
        assert_eq!(refs[1].max_size(), 3);
        assert_eq!(refs[5].max_size(), 3);
        // The trait objects outlive the call: they borrow from `binds`.
        drop(refs);
        drop(binds);
    }

    /// Stand-in session that records the cleanup calls and can fail on demand.
    struct FakeState {
        reset_fails: bool,
        rollback_fails: bool,
        calls: Vec<&'static str>,
    }

    impl SessionState for FakeState {
        fn rollback(&mut self) -> Result<(), ApiError> {
            self.calls.push("rollback");
            if self.rollback_fails {
                Err(ApiError::from_db(
                    Some("ORA-03113"),
                    "rollback failed",
                    None,
                ))
            } else {
                Ok(())
            }
        }

        fn reset(&mut self) -> Result<(), ApiError> {
            self.calls.push("reset");
            if self.reset_fails {
                Err(ApiError::from_db(Some("ORA-01031"), "reset failed", None))
            } else {
                Ok(())
            }
        }
    }

    fn fake(reset_fails: bool, rollback_fails: bool) -> FakeState {
        FakeState {
            reset_fails,
            rollback_fails,
            calls: Vec::new(),
        }
    }

    #[test]
    fn a_successful_request_returns_the_connection_to_the_pool() {
        let mut session = fake(false, false);
        let guarded = run_guarded(&mut session, |_| Ok(7));
        assert_eq!(guarded.result.unwrap(), 7);
        assert!(guarded.reusable);
        assert_eq!(session.calls, vec!["reset"]);
    }

    #[test]
    fn a_failed_reset_keeps_the_connection_out_of_the_pool() {
        let mut session = fake(true, false);
        let guarded = run_guarded(&mut session, |_| Ok(7));
        assert!(!guarded.reusable);
        // 请求本身是成功的，响应仍然返回给客户端；只是连接不再回池。
        assert_eq!(guarded.result.unwrap(), 7);
    }

    #[test]
    fn a_failed_request_is_rolled_back_and_reset_before_reuse() {
        let mut session = fake(false, false);
        let guarded = run_guarded(&mut session, |_| {
            Err::<(), _>(ApiError::invalid_body("boom"))
        });
        assert!(guarded.reusable);
        assert_eq!(session.calls, vec!["rollback", "reset"]);
        assert_eq!(guarded.result.unwrap_err().code, "PGRST102");
    }

    #[test]
    fn a_failed_rollback_keeps_the_connection_out_of_the_pool() {
        let mut session = fake(false, true);
        let guarded = run_guarded(&mut session, |_| {
            Err::<(), _>(ApiError::invalid_body("boom"))
        });
        assert!(!guarded.reusable);
        // 客户端看到的仍是原始错误，回滚失败只记日志。
        assert_eq!(guarded.result.unwrap_err().code, "PGRST102");
        assert_eq!(session.calls, vec!["rollback"]);
    }

    #[test]
    fn a_failed_reset_after_a_failed_request_keeps_the_connection_out_of_the_pool() {
        let mut session = fake(true, false);
        let guarded = run_guarded(&mut session, |_| {
            Err::<(), _>(ApiError::invalid_body("boom"))
        });
        assert!(!guarded.reusable);
        assert_eq!(guarded.result.unwrap_err().code, "PGRST102");
    }

    #[test]
    fn a_panicking_worker_keeps_the_connection_out_of_the_pool() {
        let panic_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let mut session = fake(false, false);
        let guarded = run_guarded(&mut session, |_| -> Result<(), ApiError> {
            panic!("driver panic")
        });
        std::panic::set_hook(panic_hook);

        assert!(!guarded.reusable);
        let error = guarded.result.unwrap_err();
        assert_eq!(error.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(error.message.contains("driver panic"), "{}", error.message);
    }
}
