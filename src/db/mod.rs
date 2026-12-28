//! Database access layer.
//!
//! Requests are executed as one blocking unit of work on a single pooled
//! session, which gives the same guarantees as PostgREST's
//! transaction-per-request model: role switching, session context and the
//! statements themselves happen on the same connection, and nothing leaks to
//! the next request because the session is reset before it goes back to the
//! pool.

pub mod session;

#[cfg(feature = "oracle")]
pub mod oracle;

use async_trait::async_trait;

use crate::error::ApiError;
use crate::sql::SqlQuery;

/// Outcome of the statements executed for one request.
#[derive(Debug, Clone, Default)]
pub struct QueryOutcome {
    /// One JSON document per row (column `pgrst_json`).
    pub rows: Vec<String>,
    /// Total row count when `Prefer: count=...` asked for it.
    pub total: Option<i64>,
    /// Rows affected by a mutation.
    pub affected: Option<u64>,
}

/// Work executed on one session, inside a transaction.
pub type DbJob =
    Box<dyn FnOnce(&mut dyn DbSession) -> Result<QueryOutcome, ApiError> + Send + 'static>;

#[async_trait]
pub trait Database: Send + Sync {
    async fn run(&self, job: DbJob) -> Result<QueryOutcome, ApiError>;
}

/// A pooled Oracle session.
///
/// Everything here is synchronous on purpose: the driver is blocking, so the
/// whole request runs inside `spawn_blocking`. Implementations are responsible
/// for putting the session back into a neutral state (role, schema, context)
/// before the connection is reused.
pub trait DbSession {
    /// Runs a query and collects the `pgrst_json`/`pgrst_total` columns.
    fn fetch(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError>;
    /// Runs a mutating statement.
    fn execute(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError>;
    /// Oracle has no explicit `BEGIN`; this exists so the request logic reads
    /// like PostgREST's.
    fn begin(&mut self) -> Result<(), ApiError>;
    fn commit(&mut self) -> Result<(), ApiError>;
    fn rollback(&mut self) -> Result<(), ApiError>;
    /// Enables the role taken from the JWT (`DBMS_SESSION.SET_ROLE`).
    fn set_role(&mut self, role: Option<&str>) -> Result<(), ApiError>;
    /// Switches the current schema (`ALTER SESSION SET CURRENT_SCHEMA`).
    fn set_current_schema(&mut self, schema: &str) -> Result<(), ApiError>;
    /// Publishes a value for `SYS_CONTEXT('OREST', ...)`, used by VPD policies
    /// and by the pre-request hook.
    fn set_context(&mut self, key: &str, value: &str) -> Result<(), ApiError>;
    fn set_statement_timeout(&mut self, millis: u64) -> Result<(), ApiError>;
}

/// Stand-in used when no Oracle connection is configured.
///
/// It reports PGRST002, the same error PostgREST returns when the schema cache
/// cannot be loaded because the database is unreachable.
pub struct UnavailableDatabase;

#[async_trait]
impl Database for UnavailableDatabase {
    async fn run(&self, _job: DbJob) -> Result<QueryOutcome, ApiError> {
        Err(ApiError::schema_cache_unavailable())
    }
}
