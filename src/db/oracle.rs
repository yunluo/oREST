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
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use oracledb::{Connection, Pool, PoolConfig, ToDbValue};
use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore};

use crate::config::{DbConfig, IdentifierCase};
use crate::db::session;
use crate::db::{Database, DbJob, DbSession, QueryOutcome};
use crate::error::{ApiError, ora_code};
use crate::schema::SchemaCache;
use crate::schema::load;
use crate::sql::{BindValue, JsonKind, SqlQuery};

/// How often an idle pooled connection is pinged before being reused.
const PING_INTERVAL: Duration = Duration::from_secs(60);

/// After a failed pool rebuild, wait at least this long before trying again:
/// with the database unreachable every request would otherwise pay a connect
/// timeout while holding the rebuild lock.
const REBUILD_BACKOFF: Duration = Duration::from_secs(1);

/// `db-pool-max-lifetime` / `db-pool-max-idletime` as durations; `None` means
/// the corresponding recycling is disabled (PostgREST uses `0` for that).
#[derive(Debug, Clone, Copy, Default)]
struct PoolLimits {
    max_lifetime: Option<Duration>,
    max_idletime: Option<Duration>,
}

impl PoolLimits {
    fn from_config(config: &DbConfig) -> Self {
        Self {
            max_lifetime: seconds(config.pool_max_lifetime),
            max_idletime: seconds(config.pool_max_idletime),
        }
    }
}

/// `0` disables a limit, which is what PostgREST's pool settings document.
fn seconds(value: u64) -> Option<Duration> {
    (value > 0).then(|| Duration::from_secs(value))
}

/// One generation of the connection pool.
///
/// A generation is replaced as a whole when it runs out of usable slots or
/// reaches its lifetime, which is how the process recovers without a restart
/// (see [`OracleDatabase::rebuild_pool`]).
struct PoolGeneration {
    pool: Arc<Pool>,
    /// One permit per pool slot. A discarded session keeps its permit for good,
    /// so the semaphore models the slots the pool can no longer serve and a
    /// rebuild starts with the full capacity again.
    slots: Arc<Semaphore>,
    /// Sessions that must never serve another request. They are held here until
    /// the whole generation is replaced: dropping them hands them back to the
    /// old pool, which is closed at that point, so their physical connections
    /// do not pile up.
    discarded: Arc<Mutex<Vec<Discarded>>>,
    created: Instant,
}

/// A session that could not be reset, kept out of the pool for good.
struct Discarded {
    /// Held, never read: dropping is what must NOT hand it back to the pool.
    _connection: Connection,
    _permit: OwnedSemaphorePermit,
}

impl PoolGeneration {
    fn new(pool: Pool, capacity: usize) -> Self {
        Self {
            pool: Arc::new(pool),
            slots: Arc::new(Semaphore::new(capacity)),
            discarded: Arc::new(Mutex::new(Vec::new())),
            created: Instant::now(),
        }
    }

    fn discarded_count(&self) -> usize {
        self.discarded.lock().map(|list| list.len()).unwrap_or(0)
    }
}

impl Drop for PoolGeneration {
    fn drop(&mut self) {
        // Take the discarded sessions out first: the pool is closed right after,
        // so handing them back is what closes their physical connections.
        if let Ok(mut discarded) = self.discarded.lock() {
            discarded.clear();
        }
    }
}

/// Whether the pool has to be replaced: either every slot is held by a
/// discarded session, or the pool is older/idler than the configured limits.
fn pool_is_stale(
    discarded: usize,
    capacity: usize,
    age: Duration,
    idle: Duration,
    limits: PoolLimits,
) -> bool {
    discarded >= capacity
        || limits.max_lifetime.is_some_and(|limit| age >= limit)
        || limits.max_idletime.is_some_and(|limit| idle >= limit)
}

/// Pool parameters, shared by the initial pool and by every rebuild.
fn pool_config(config: &DbConfig) -> Result<PoolConfig, ApiError> {
    Ok(PoolConfig::default()
        .set_credentials(&config.user, &config.password)
        .set_connect_string(&config.connect_string)
        .map_err(|error| {
            ApiError::schema_cache_unavailable()
                .with_details(format!("invalid connect string: {error}"))
        })?
        .set_min_connections(config.pool_min as usize)
        .set_max_connections(config.pool_size as usize)
        .set_ping_interval(Some(PING_INTERVAL)))
}

pub struct OracleDatabase {
    /// The pool generation in use. Replacing it closes the previous pool, which
    /// is how leaked slots and stale connections are recovered from.
    generation: Arc<RwLock<PoolGeneration>>,
    /// Pool parameters kept for rebuilding.
    pool_config: PoolConfig,
    default_schema: String,
    statement_timeout_ms: Option<u64>,
    /// Whether `DBMS_SESSION.SET_CONTEXT` is used, which decides if the session
    /// reset has to clear the `OREST` namespace as well.
    jwt_context: bool,
    /// Upper bound for waiting on a free slot (`db-pool-acquisition-timeout`).
    pool_timeout: Option<Duration>,
    pool_limits: PoolLimits,
    max_connections: usize,
    /// Milliseconds since `started` at the last request, for the idle limit.
    last_used: AtomicU64,
    /// When the last pool rebuild failed, for [`REBUILD_BACKOFF`].
    last_rebuild_failure: Mutex<Option<Instant>>,
    /// Pool generations created so far, for logs and tests.
    rebuilds: AtomicUsize,
    started: Instant,
}

impl OracleDatabase {
    pub fn connect(config: &DbConfig) -> Result<Self, ApiError> {
        let pool_config = pool_config(config)?;
        let pool = oracledb::create_pool(pool_config.clone()).map_err(driver_error)?;
        let max_connections = config.pool_size as usize;
        Ok(Self {
            generation: Arc::new(RwLock::new(PoolGeneration::new(pool, max_connections))),
            pool_config,
            default_schema: config.schemas.first().cloned().unwrap_or_default(),
            statement_timeout_ms: config.statement_timeout_ms,
            jwt_context: config.jwt_context,
            pool_timeout: seconds(config.pool_acquisition_timeout),
            pool_limits: PoolLimits::from_config(config),
            max_connections,
            last_used: AtomicU64::new(0),
            last_rebuild_failure: Mutex::new(None),
            rebuilds: AtomicUsize::new(1),
            started: Instant::now(),
        })
    }

    /// Runs `work` on a pooled session, never leaking session state.
    ///
    /// The connection goes back to the pool only when the work finished, the
    /// transaction was rolled back (when the work failed) and the session was
    /// reset. Anything else - a failed reset, a failed rollback, a panic inside
    /// `work` - means the role, `CURRENT_SCHEMA` or the `OREST` context of this
    /// request may still be on the session, so the connection is discarded
    /// instead of being handed to the next request. A pool that ran out of
    /// usable slots this way is replaced, so PGRST003 never becomes permanent.
    pub async fn with_session<T, F>(&self, work: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(&mut OracleSession) -> Result<T, ApiError> + Send + 'static,
    {
        self.recycle_if_needed().await?;
        self.last_used.store(self.now_millis(), Ordering::Relaxed);

        // The read guard is held across `acquire`, so a rebuild cannot replace
        // the pool between handing out one of its connections and closing it.
        let generation = self.generation.clone().read_owned().await;
        let permit = self.acquire_permit(&generation.slots).await?;
        let pool = generation.pool.clone();
        let discarded = generation.discarded.clone();
        let default_schema = self.default_schema.clone();
        let statement_timeout_ms = self.statement_timeout_ms;
        let jwt_context = self.jwt_context;
        let task = tokio::task::spawn_blocking(move || {
            let connection = pool.acquire().map_err(|error| {
                // No connection from the pool: the database is unreachable or
                // the pool is closed. Both are retryable 503s (PGRST003).
                ApiError::connection_pool_timeout().with_details(error.to_string())
            })?;
            // The connection is ours now and this request never touches the
            // pool again, so a rebuild no longer has to wait for it.
            drop(generation);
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
            if guarded.reusable {
                drop(permit);
            } else {
                discard_session(session.take_connection(), permit, &discarded);
            }
            guarded.result
        });
        task.await.map_err(|error| {
            ApiError::from_db(None, format!("the database worker failed: {error}"), None)
        })?
    }

    /// Milliseconds since the database was opened.
    fn now_millis(&self) -> u64 {
        self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    /// How long the pool has been unused.
    fn idle_for(&self) -> Duration {
        let now = self.now_millis();
        Duration::from_millis(now.saturating_sub(self.last_used.load(Ordering::Relaxed)))
    }

    /// Takes one pool slot, waiting at most `db-pool-acquisition-timeout`.
    async fn acquire_permit(
        &self,
        slots: &Arc<Semaphore>,
    ) -> Result<OwnedSemaphorePermit, ApiError> {
        let acquire = slots.clone().acquire_owned();
        let permit = match self.pool_timeout {
            Some(limit) => match tokio::time::timeout(limit, acquire).await {
                Ok(permit) => permit,
                Err(_) => {
                    return Err(ApiError::connection_pool_timeout().with_details(format!(
                        "no connection became available within {} seconds",
                        limit.as_secs()
                    )));
                }
            },
            None => acquire.await,
        };
        permit.map_err(|_| ApiError::from_db(None, "the connection pool slots were closed", None))
    }

    /// Replaces the pool when it has no usable slot left or reached its
    /// lifetime/idle limit.
    async fn recycle_if_needed(&self) -> Result<(), ApiError> {
        let stale = {
            let generation = self.generation.read().await;
            pool_is_stale(
                generation.discarded_count(),
                self.max_connections,
                generation.created.elapsed(),
                self.idle_for(),
                self.pool_limits,
            )
        };
        if stale {
            self.rebuild_pool().await
        } else {
            Ok(())
        }
    }

    /// Swaps in a freshly created pool and releases the previous generation.
    ///
    /// Requests that already hold a connection of the old generation are not
    /// affected: they never acquire from the pool again.
    async fn rebuild_pool(&self) -> Result<(), ApiError> {
        let mut generation = self.generation.clone().write_owned().await;
        // Another request may have rebuilt the pool while this one waited for
        // the lock, so decide again instead of replacing a fresh pool.
        if !pool_is_stale(
            generation.discarded_count(),
            self.max_connections,
            generation.created.elapsed(),
            self.idle_for(),
            self.pool_limits,
        ) {
            return Ok(());
        }
        if self.rebuild_backoff_active() {
            return Err(ApiError::connection_pool_timeout()
                .with_details("the connection pool is being rebuilt"));
        }
        let config = self.pool_config.clone();
        let pool = tokio::task::spawn_blocking(move || oracledb::create_pool(config))
            .await
            .map_err(|error| {
                ApiError::from_db(None, format!("the pool worker failed: {error}"), None)
            })?
            .map_err(|error| {
                self.record_rebuild_failure();
                driver_error(error)
            })?;
        let rebuilds = self.rebuilds.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::warn!(
            discarded = generation.discarded_count(),
            generation = rebuilds,
            "replacing the connection pool"
        );
        *generation = PoolGeneration::new(pool, self.max_connections);
        self.last_used.store(self.now_millis(), Ordering::Relaxed);
        if let Ok(mut failed_at) = self.last_rebuild_failure.lock() {
            *failed_at = None;
        }
        Ok(())
    }

    /// Whether the last rebuild attempt failed too recently to retry.
    fn rebuild_backoff_active(&self) -> bool {
        self.last_rebuild_failure
            .lock()
            .ok()
            .and_then(|failed_at| *failed_at)
            .is_some_and(|failed_at| failed_at.elapsed() < REBUILD_BACKOFF)
    }

    fn record_rebuild_failure(&self) {
        if let Ok(mut failed_at) = self.last_rebuild_failure.lock() {
            *failed_at = Some(Instant::now());
        }
    }
}

/// Keeps a session that could not be reset out of the pool until its whole
/// generation is replaced.
fn discard_session(
    connection: Connection,
    permit: OwnedSemaphorePermit,
    discarded: &Mutex<Vec<Discarded>>,
) {
    match discarded.lock() {
        Ok(mut list) => list.push(Discarded {
            _connection: connection,
            _permit: permit,
        }),
        Err(_) => {
            // A poisoned lock can only come from a panic in another worker;
            // leaking is still better than putting the session back.
            std::mem::forget(connection);
            std::mem::forget(permit);
        }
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
        self.run(&session::reset(&self.default_schema, self.jwt_context)?)
            .map(|_| ())
    }

    /// Pins the date and timestamp formats of the session to ISO-8601, so that
    /// text binds compare correctly against `DATE`/`TIMESTAMP` columns. One
    /// anonymous block, one round trip.
    fn set_nls_formats(&mut self) -> Result<(), ApiError> {
        self.run(&session::nls_block()).map(|_| ())
    }

    /// Hands the connection to the pool generation's graveyard instead of
    /// returning it to the pool.
    ///
    /// `oracledb` 26.0.0-beta.7 has no "destroy this pooled connection" API:
    /// `Connection::close()` and the `Drop` implementation both hand the
    /// connection back to the pool, which only drops it when the *transport* is
    /// known to be broken. A healthy session that still carries the role or the
    /// context of the request that just failed would be reused, so the caller
    /// keeps it aside until the whole pool generation is replaced (see
    /// [`OracleDatabase::rebuild_pool`]).
    fn take_connection(self) -> Connection {
        self.connection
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
        // A legacy server has no `pgrst_json`: the plain columns assemble into
        // the JSON documents the rest of the pipeline expects.
        let assembly = query.assembly.as_ref();
        let total_index = columns
            .iter()
            .position(|column| column.name().eq_ignore_ascii_case("pgrst_total"));
        let missing = |name: &str| {
            ApiError::from_db(
                None,
                format!("the statement did not return the {name} column"),
                None,
            )
        };
        let mut key_indexes = Vec::with_capacity(assembly.map_or(1, |a| a.keys.len()));
        let keys: Vec<(&str, JsonKind)> = match assembly {
            Some(assembly) => assembly
                .keys
                .iter()
                .map(|(key, kind)| (key.as_str(), *kind))
                .collect(),
            None => vec![("pgrst_json", JsonKind::Text)],
        };
        for (key, _) in &keys {
            let Some(index) = columns
                .iter()
                .position(|column| column.name().eq_ignore_ascii_case(key))
            else {
                return Err(missing(key));
            };
            key_indexes.push(index);
        }

        let mut rows = Vec::new();
        let mut total = None;
        for row in cursor {
            let row = row.map_err(driver_error)?;
            match assembly {
                Some(assembly) => {
                    let mut values = Vec::with_capacity(assembly.keys.len());
                    for index in &key_indexes {
                        values.push(plain_value(&row, *index)?);
                    }
                    rows.push(crate::sql::assemble_row(assembly, &values)?);
                }
                None => rows.push(json_value(&row, key_indexes[0])?),
            }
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
/// `BindValue::Bool` is bound as `NUMBER(1)` (`1`/`0`): Oracle only has a SQL
/// `BOOLEAN` type from 23ai, and pre-23ai servers reject the `BOOLEAN` bind
/// type outright.
pub struct PreparedBinds(Vec<Prepared>);

enum Prepared {
    Text(Option<String>),
    Number(Option<i64>),
    Bytes(Option<Vec<u8>>),
}

impl Prepared {
    fn as_db_value(&self) -> &dyn ToDbValue {
        match self {
            Prepared::Text(value) => value,
            Prepared::Number(value) => value,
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
                    BindValue::Bool(value) => Prepared::Number(Some(i64::from(*value))),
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

/// Reads a plain column as text; `NULL` is `None`. Same `CLOB` fallback as
/// [`json_value`].
///
/// The legacy (pre-12.2) projection returns plain SQL columns instead of a
/// `pgrst_json` CLOB, so the fetch layer has to turn each column's native value
/// into the JSON text the response expects. `DATE`/`TIMESTAMP`, binary
/// floats/doubles, booleans and RAW need their own conversions: the driver's
/// `String` conversion only handles character types, ROWID and NUMBER.
fn plain_value(row: &oracledb::Row, index: usize) -> Result<Option<String>, ApiError> {
    let db_type = row.columns()[index].db_type();
    if db_type.is_date_type() {
        // `OracleTimestamp` covers DATE, TIMESTAMP, TIMESTAMP WITH [LOCAL]
        // TIME ZONE and renders ISO-8601 via Display.
        return row
            .get::<Option<oracledb::OracleTimestamp>>(index)
            .map(|value| value.map(|timestamp| timestamp.to_string()))
            .map_err(driver_error);
    }
    if db_type == oracledb::DB_TYPE_BINARY_FLOAT {
        return row
            .get::<Option<f32>>(index)
            .map(|value| value.map(|number| number.to_string()))
            .map_err(driver_error);
    }
    if db_type == oracledb::DB_TYPE_BINARY_DOUBLE {
        return row
            .get::<Option<f64>>(index)
            .map(|value| value.map(|number| number.to_string()))
            .map_err(driver_error);
    }
    if db_type == oracledb::DB_TYPE_BOOLEAN {
        return row
            .get::<Option<bool>>(index)
            .map(|value| value.map(|flag| flag.to_string()))
            .map_err(driver_error);
    }
    if db_type.is_binary_type() {
        return row
            .get::<Option<Vec<u8>>>(index)
            .map(|value| value.map(|bytes| hex_bytes(&bytes)))
            .map_err(driver_error);
    }
    match row.get::<Option<String>>(index) {
        Ok(value) => Ok(value),
        Err(string_error) => match row.get::<oracledb::Lob>(index) {
            Ok(mut lob) => {
                let mut buffer = Vec::new();
                lob.read_to_end(&mut buffer)
                    .map_err(|error| ApiError::from_db(None, error.to_string(), None))?;
                let text = String::from_utf8(buffer)
                    .map_err(|error| ApiError::from_db(None, error.to_string(), None))?;
                Ok(Some(text))
            }
            Err(_) => Err(driver_error(string_error)),
        },
    }
}

/// `\x`-prefixed lowercase hex, the same shape PostgreSQL's `bytea` output
/// uses. Legacy JSON assembly can only emit a string for binary columns.
fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("\\x");
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Maps a driver error to the PostgREST-shaped error model, keeping the `ORA`
/// code so clients can tell constraint violations from connection failures.
pub fn driver_error(error: oracledb::Error) -> ApiError {
    let message = error.to_string();
    let code =
        ora_code(&message).or_else(|| error.db_error_code().map(|code| format!("ORA-{code:05}")));
    ApiError::from_db(code.as_deref(), message, None)
}

impl OracleDatabase {
    /// Loads a fresh schema cache from the data dictionary through this pool.
    ///
    /// The caller owns the generation that publishes the result: a failed load
    /// must leave the previous cache serving, so nothing is written here.
    pub async fn load_schema(
        &self,
        schemas: &[String],
        identifier_case: IdentifierCase,
    ) -> Result<SchemaCache, ApiError> {
        let schemas = schemas.to_vec();
        self.with_session(move |session| load::load(session, &schemas, identifier_case))
            .await
    }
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
        // Booleans are bound as NUMBER (1/0): pre-23ai Oracle rejects the
        // BOOLEAN bind type.
        assert_eq!(refs[4].db_type(), oracledb::DB_TYPE_NUMBER);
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
    fn the_pool_config_follows_the_settings() {
        let db_config = crate::config::DbConfig {
            pool_size: 7,
            pool_min: 2,
            ..Default::default()
        };
        let pool = pool_config(&db_config).unwrap();
        assert_eq!(pool.max_connections(), 7);
        assert_eq!(pool.min_connections(), 2);
        assert_eq!(pool.ping_interval(), Some(PING_INTERVAL));
    }

    #[test]
    fn a_pool_is_replaced_when_every_slot_is_discarded() {
        let no_limits = PoolLimits::default();
        // 槽位全被"不能复位的会话"占住时必须换池，否则 PGRST003 就是终点了。
        assert!(pool_is_stale(
            10,
            10,
            Duration::ZERO,
            Duration::ZERO,
            no_limits
        ));
        assert!(!pool_is_stale(
            9,
            10,
            Duration::ZERO,
            Duration::ZERO,
            no_limits
        ));
    }

    #[test]
    fn a_pool_is_replaced_at_its_lifetime_and_idle_limits() {
        let limits = PoolLimits {
            max_lifetime: seconds(1800),
            max_idletime: seconds(30),
        };
        assert!(!pool_is_stale(
            0,
            10,
            Duration::from_secs(1799),
            Duration::from_secs(29),
            limits
        ));
        assert!(pool_is_stale(
            0,
            10,
            Duration::from_secs(1800),
            Duration::ZERO,
            limits
        ));
        assert!(pool_is_stale(
            0,
            10,
            Duration::ZERO,
            Duration::from_secs(30),
            limits
        ));

        // `0` disables the corresponding recycling.
        let disabled = PoolLimits {
            max_lifetime: seconds(0),
            max_idletime: seconds(0),
        };
        assert!(disabled.max_lifetime.is_none() && disabled.max_idletime.is_none());
        assert!(!pool_is_stale(
            0,
            10,
            Duration::from_secs(86_400),
            Duration::from_secs(86_400),
            disabled
        ));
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
