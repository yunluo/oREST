//! HTTP layer: routing, content negotiation, and the read path.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde::Serialize;
use tokio::sync::RwLock;

use crate::api::media_type::{self, MediaType};
use crate::api::preferences::{
    CountKind, Handling, Missing, Preferences, Representation, Transaction,
};
use crate::api::range::RangeQuery;
use crate::auth::{AuthContext, JwtAuthenticator};
use crate::config::{AppConfig, OpenApiMode};
use crate::db::{Database, DbJob, DbSession, QueryOutcome, UnavailableDatabase};
use crate::error::ApiError;
use crate::plan::write;
use crate::plan::{InsertRow, MutationKind, ReadPlan};
use crate::queries::Queries;
use crate::query::QueryParams;
use crate::schema::SchemaCache;
use crate::sql::{self, BindValue};

/// How long the startup task waits before retrying a failed schema load.
const SCHEMA_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// One immutable generation of the application state.
///
/// A reload builds a complete new generation — configuration, authenticator,
/// schema cache, query scripts and connection pool — and swaps it in with a
/// single write. A request takes one `Arc<Generation>` when it starts and uses
/// it until its response is rendered, so a swap never changes the data
/// underneath an in-flight request: the old generation (and its pool) is
/// released when the last request holding it finishes. A generation that fails
/// to build is dropped before the swap, so the previous one keeps serving.
pub struct Generation {
    pub config: Arc<AppConfig>,
    pub auth: Arc<JwtAuthenticator>,
    pub schema: Arc<SchemaCache>,
    pub queries: Arc<Queries>,
    pub db: Arc<dyn Database>,
}

/// The state of one generation, as handed to [`AppState::new`].
pub struct AppParts {
    pub config: AppConfig,
    pub schema: SchemaCache,
    pub database: Arc<dyn Database>,
    pub queries: Queries,
    /// Whether the schema cache was loaded successfully.
    pub schema_loaded: bool,
    /// Configuration file a reload re-reads; `None` means the environment.
    pub config_path: Option<PathBuf>,
}

pub struct AppState {
    generation: RwLock<Arc<Generation>>,
    /// `false` until a schema cache could be loaded at least once; requests
    /// report PGRST002/503 while it is false, like PostgREST does.
    schema_loaded: AtomicBool,
    /// Serialises reloads, so two triggers cannot build generations at once.
    reload: tokio::sync::Mutex<()>,
    config_path: Option<PathBuf>,
    /// Monotonic counter, reported by `/_reload` and logged.
    generations: AtomicU64,
}

impl AppState {
    /// Builds a state from already-resolved parts (tests, and the successful
    /// path of [`AppState::start`]).
    pub fn new(parts: AppParts) -> Arc<Self> {
        let generation = Generation {
            auth: Arc::new(JwtAuthenticator::from_config(&parts.config.auth)),
            config: Arc::new(parts.config),
            schema: Arc::new(parts.schema),
            queries: Arc::new(parts.queries),
            db: parts.database,
        };
        Arc::new(Self {
            generation: RwLock::new(Arc::new(generation)),
            schema_loaded: AtomicBool::new(parts.schema_loaded),
            reload: tokio::sync::Mutex::new(()),
            config_path: parts.config_path,
            generations: AtomicU64::new(1),
        })
    }

    /// Builds the first generation. When the database cannot be read the server
    /// still starts (reporting PGRST002) and keeps retrying in the background,
    /// which is also how a database that comes up later is picked up.
    pub async fn start(config: AppConfig, config_path: Option<PathBuf>) -> Arc<Self> {
        let queries = Arc::new(Queries::load(&config));
        match build_generation(config.clone(), queries.clone()).await {
            Ok(generation) => {
                tracing::info!(
                    relations = generation.schema.relations().count(),
                    routines = generation.schema.routines().count(),
                    scripts = generation.queries.list().len(),
                    "schema cache loaded"
                );
                Arc::new(Self {
                    generation: RwLock::new(Arc::new(generation)),
                    schema_loaded: AtomicBool::new(true),
                    reload: tokio::sync::Mutex::new(()),
                    config_path,
                    generations: AtomicU64::new(1),
                })
            }
            Err(error) => {
                tracing::error!(
                    %error,
                    "could not load the schema cache; serving PGRST002 and retrying in the background"
                );
                let state = Arc::new(Self {
                    generation: RwLock::new(Arc::new(fallback_generation(config, queries))),
                    schema_loaded: AtomicBool::new(false),
                    reload: tokio::sync::Mutex::new(()),
                    config_path,
                    generations: AtomicU64::new(0),
                });
                spawn_schema_retry(state.clone());
                state
            }
        }
    }

    /// The generation a request runs on. Cloning the `Arc` here is what keeps
    /// the old generation alive for the whole request across a reload.
    pub async fn generation(&self) -> Arc<Generation> {
        self.generation.read().await.clone()
    }

    pub fn is_loaded(&self) -> bool {
        self.schema_loaded.load(Ordering::Relaxed)
    }

    /// CORS is attached to the router at startup, so it is not reloadable.
    pub fn cors_origins(&self) -> Vec<String> {
        self.generation
            .try_read()
            .map(|generation| generation.config.server.cors_allowed_origins.clone())
            .unwrap_or_default()
    }

    /// Checks the `X-OREST-Reload-Token` header against `server-reload-token`.
    /// Without a configured token the endpoint does not exist.
    pub async fn authorize_reload(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let generation = self.generation.read().await;
        let Some(expected) = generation.config.server.reload_token.as_deref() else {
            return Err(ApiError::invalid_resource_path());
        };
        let provided = headers
            .get("x-orest-reload-token")
            .and_then(|value| value.to_str().ok());
        match provided {
            Some(provided) if secret_eq(provided, expected) => Ok(()),
            _ => Err(ApiError::reload_forbidden()),
        }
    }

    /// Builds the next generation and swaps it in.
    ///
    /// Everything — configuration file, connection pool, schema cache and query
    /// scripts — is built before the swap. On any failure the new generation is
    /// dropped and the previous one keeps serving unchanged.
    pub async fn reload(&self) -> Result<ReloadReport, ApiError> {
        let _serialised = self.reload.lock().await;
        let config = AppConfig::load(self.config_path.as_deref())
            .map_err(|error| ApiError::reload_failed(format!("{error}")))?;
        let queries = Arc::new(Queries::load(&config));
        let scripts = queries.list().len();
        let generation = build_generation(config, queries).await?;

        let relations = generation.schema.relations().count();
        let routines = generation.schema.routines().count();
        *self.generation.write().await = Arc::new(generation);
        self.schema_loaded.store(true, Ordering::Relaxed);
        let generation = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::info!(generation, relations, routines, scripts, "reloaded");
        Ok(ReloadReport {
            generation,
            relations,
            routines,
            scripts,
        })
    }
}

/// Result of a reload, returned by `POST /_reload`.
#[derive(Debug, Clone, Serialize)]
pub struct ReloadReport {
    pub generation: u64,
    pub relations: usize,
    pub routines: usize,
    pub scripts: usize,
}

async fn build_generation(
    config: AppConfig,
    queries: Arc<Queries>,
) -> Result<Generation, ApiError> {
    let (db, schema) = build_database(&config).await?;
    Ok(Generation {
        auth: Arc::new(JwtAuthenticator::from_config(&config.auth)),
        config: Arc::new(config),
        schema: Arc::new(schema),
        queries,
        db,
    })
}

/// The generation used while the database is unreachable: the configuration and
/// query scripts are served, the schema cache is empty and every statement
/// reports PGRST002.
fn fallback_generation(config: AppConfig, queries: Arc<Queries>) -> Generation {
    let schema = SchemaCache::new(config.db.schemas.clone(), config.db.identifier_case);
    Generation {
        auth: Arc::new(JwtAuthenticator::from_config(&config.auth)),
        config: Arc::new(config),
        schema: Arc::new(schema),
        queries,
        db: Arc::new(UnavailableDatabase),
    }
}

fn spawn_schema_retry(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SCHEMA_RETRY_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            match state.reload().await {
                Ok(report) => {
                    tracing::info!(
                        generation = report.generation,
                        relations = report.relations,
                        "schema cache loaded after retrying"
                    );
                    break;
                }
                Err(error) => tracing::warn!(%error, "the schema cache still cannot be loaded"),
            }
        }
    });
}

/// Opens a pool and loads a fresh schema cache.
#[cfg(feature = "oracle")]
async fn build_database(config: &AppConfig) -> Result<(Arc<dyn Database>, SchemaCache), ApiError> {
    let database = Arc::new(crate::db::oracle::OracleDatabase::connect(&config.db)?);
    let schema = database
        .load_schema(&config.db.schemas, config.db.identifier_case)
        .await?;
    let database: Arc<dyn Database> = database;
    Ok((database, schema))
}

/// Without the driver there is nothing to load: the server stays usable offline
/// with an empty cache, and every statement reports PGRST002.
#[cfg(not(feature = "oracle"))]
async fn build_database(config: &AppConfig) -> Result<(Arc<dyn Database>, SchemaCache), ApiError> {
    Ok((
        Arc::new(UnavailableDatabase),
        SchemaCache::new(config.db.schemas.clone(), config.db.identifier_case),
    ))
}

/// Constant-time comparison for the reload token, so its shape cannot be probed
/// by timing an early mismatch.
fn secret_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut difference = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        difference |= usize::from(a ^ b);
    }
    difference == 0
}

pub fn router(state: Arc<AppState>) -> Router {
    let origins = state.cors_origins();
    Router::new()
        .route("/", get(root).head(root))
        .route("/rpc/{name}", get(rpc).post(rpc))
        .route("/_reload", any(reload))
        .route("/_QUERIES/{location}/{name}", any(query_script))
        .route(
            "/{table}",
            get(table_read)
                .head(table_read)
                .post(mutation)
                .patch(mutation)
                .put(mutation)
                .delete(mutation)
                .options(options),
        )
        .fallback(not_found)
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .layer(cors(&origins))
        .with_state(state)
}

/// PostgREST allows every origin by default; `server-cors-allowed-origins`
/// narrows that down.
fn cors(allowed_origins: &[String]) -> tower_http::cors::CorsLayer {
    use tower_http::cors::{Any, CorsLayer};

    if allowed_origins.is_empty() || allowed_origins.iter().any(|origin| origin == "*") {
        return CorsLayer::permissive();
    }
    let origins: Vec<HeaderValue> = allowed_origins
        .iter()
        .filter_map(|origin| HeaderValue::from_str(origin).ok())
        .collect();
    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods(Any)
        .allow_headers(Any)
}

/// `GET /`: the OpenAPI document.
///
/// The document is generated from the schema cache, which is already filtered
/// by privileges, so the endpoint authenticates like every other one: with
/// anonymous access disabled a request without a token is a 401 (PGRST302)
/// instead of a schema listing.
async fn root(
    State(state): State<Arc<AppState>>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if !state.is_loaded() {
        return Err(ApiError::schema_cache_unavailable());
    }
    let generation = state.generation().await;
    let pairs = parse_query(raw_query.as_deref());
    let access_token = pairs
        .iter()
        .find(|(key, _)| key == "access_token")
        .and_then(|(_, value)| value.clone());
    authenticate(&generation, &headers, access_token.as_deref())?;

    if matches!(generation.config.server.openapi_mode, OpenApiMode::Disabled) {
        return Err(ApiError::openapi_disabled());
    }
    let document = crate::openapi::document(
        generation.schema.as_ref(),
        generation.queries.as_ref(),
        env!("CARGO_PKG_VERSION"),
    );

    let body = serde_json::to_vec(&document).unwrap_or_default();
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/openapi+json; charset=utf-8"),
    );
    Ok(response)
}

async fn table_read(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, ApiError> {
    if !state.is_loaded() {
        return Err(ApiError::schema_cache_unavailable());
    }
    let generation = state.generation().await;
    let pairs = parse_query(raw_query.as_deref());
    let access_token = pairs
        .iter()
        .find(|(key, _)| key == "access_token")
        .and_then(|(_, value)| value.clone());
    let params = QueryParams::parse(
        &pairs
            .iter()
            .filter(|(key, _)| key != "access_token")
            .cloned()
            .collect::<Vec<_>>(),
    )?;

    let preferences = preferences(&headers);
    preferences.validate()?;

    let accept = header_value(&headers, header::ACCEPT);
    let media = media_type::negotiate(accept.as_deref(), &producible_media_types())?;

    let range = request_range(&params, &headers)?;
    let auth = authenticate(&generation, &headers, access_token.as_deref())?;
    let profile = schema_profile(&generation, &headers)?;

    let (plan, schema_name) = {
        let schema = generation.schema.as_ref();
        let relation = schema
            .relation(&profile, &table)
            .ok_or_else(|| ApiError::table_not_found(&profile, &table))?;
        let plan = ReadPlan::build(
            schema,
            relation,
            &params,
            range,
            preferences.count,
            media.nulls_stripped(),
            generation.config.db.max_rows,
        )?;
        let schema_name = plan.schema.clone();
        (plan, schema_name)
    };

    let query = sql::build_read(&plan)?;
    let role = auth.role.clone();
    let claims = JwtAuthenticator::claims_json(&auth);
    let jwt_context = generation.config.db.jwt_context;
    let job: DbJob = Box::new(move |session: &mut dyn DbSession| {
        session.set_role(role.as_deref())?;
        session.set_current_schema(&schema_name)?;
        if jwt_context {
            session.set_context("request.jwt.claims", &claims)?;
        }
        session.begin()?;
        let outcome = session.fetch(&query)?;
        session.commit()?;
        Ok(outcome)
    });

    let outcome = generation.db.run(job).await?;
    respond_read(media, outcome, range, preferences, method == Method::HEAD)
}

/// `GET|POST /rpc/{name}`.
///
/// Arguments come from the query string and, for `POST`, from a JSON body;
/// a non-JSON body is bound to the single input parameter, which is how
/// PostgREST treats `text/plain` and `application/octet-stream` payloads.
async fn rpc(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    method: Method,
    body: Bytes,
) -> Result<Response, ApiError> {
    if !state.is_loaded() {
        return Err(ApiError::schema_cache_unavailable());
    }
    if !matches!(method, Method::GET | Method::HEAD | Method::POST) {
        return Err(ApiError::unsupported_method(&format!(
            "{method} /rpc/{name}"
        )));
    }
    let generation = state.generation().await;

    let preferences = preferences(&headers);
    preferences.validate()?;
    let accept = header_value(&headers, header::ACCEPT);
    let media = media_type::negotiate(accept.as_deref(), &producible_media_types())?;

    let pairs = parse_query(raw_query.as_deref());
    let access_token = pairs
        .iter()
        .find(|(key, _)| key == "access_token")
        .and_then(|(_, value)| value.clone());
    let auth = authenticate(&generation, &headers, access_token.as_deref())?;
    let profile = schema_profile(&generation, &headers)?;
    let arguments = rpc_arguments(&pairs, &body)?;

    let routine = generation
        .schema
        .routine(&profile, &name)
        .ok_or_else(|| ApiError::no_rpc(&profile, &name))?
        .clone();
    let call = sql::rpc::build(&routine, &arguments)?;

    let role = auth.role.clone();
    let claims = JwtAuthenticator::claims_json(&auth);
    let jwt_context = generation.config.db.jwt_context;
    let schema_name = routine.schema.clone();
    let is_call = matches!(call, sql::rpc::RpcCall::Call(_));
    let wrapped = matches!(&call, sql::rpc::RpcCall::Query { wrapped: true, .. })
        && preferences.representation != Some(Representation::None);

    let job: DbJob = Box::new(move |session: &mut dyn DbSession| {
        session.set_role(role.as_deref())?;
        session.set_current_schema(&schema_name)?;
        if jwt_context {
            session.set_context("request.jwt.claims", &claims)?;
        }
        session.begin()?;
        let outcome = match call {
            sql::rpc::RpcCall::Query { query, .. } => session.fetch(&query)?,
            sql::rpc::RpcCall::Call(query) => {
                session.execute(&query)?;
                QueryOutcome {
                    affected: Some(0),
                    ..QueryOutcome::default()
                }
            }
        };
        session.commit()?;
        Ok(outcome)
    });

    let outcome = generation.db.run(job).await?;
    respond_rpc(
        media,
        outcome.rows,
        is_call,
        wrapped,
        preferences,
        method == Method::HEAD,
    )
}

fn respond_rpc(
    media: MediaType,
    rows: Vec<String>,
    is_call: bool,
    wrapped: bool,
    preferences: Preferences,
    head: bool,
) -> Result<Response, ApiError> {
    if is_call || preferences.representation == Some(Representation::None) {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let body = match rows.into_iter().next() {
        Some(document) => {
            if wrapped {
                let parsed: serde_json::Value = serde_json::from_str(&document).map_err(|_| {
                    ApiError::invalid_body("the routine did not return a JSON document")
                })?;
                parsed
                    .get(sql::rpc::RESULT_KEY)
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "null".to_string())
            } else {
                document
            }
        }
        None => "null".to_string(),
    };

    let mut response = Response::new(Body::from(if head { String::new() } else { body }));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&media.content_type())
            .unwrap_or_else(|_| HeaderValue::from_static("application/json; charset=utf-8")),
    );
    if let Some(applied) = preferences.applied_header()
        && let Ok(value) = HeaderValue::from_str(&applied)
    {
        headers.insert("Preference-Applied", value);
    }
    Ok(response)
}

/// Query parameters and JSON body merged into named routine arguments. The
/// query-string grammar keys (`select`, `order`, ...) are not arguments.
fn rpc_arguments(
    pairs: &[(String, Option<String>)],
    body: &Bytes,
) -> Result<Vec<(String, BindValue)>, ApiError> {
    const GRAMMAR: &[&str] = &[
        "select",
        "columns",
        "on_conflict",
        "order",
        "limit",
        "offset",
        "and",
        "or",
        "not.and",
        "not.or",
        "access_token",
    ];
    let mut arguments: Vec<(String, BindValue)> = Vec::new();
    for (key, value) in pairs {
        if GRAMMAR.contains(&key.as_str()) || key.contains('.') {
            continue;
        }
        let Some(value) = value else { continue };
        arguments.push((key.clone(), BindValue::Text(value.clone())));
    }

    if !body.is_empty() {
        match serde_json::from_slice::<serde_json::Value>(body) {
            Ok(serde_json::Value::Object(object)) => {
                for (key, value) in object {
                    let bind = BindValue::from_json(&value);
                    match arguments
                        .iter_mut()
                        .find(|(name, _)| name.eq_ignore_ascii_case(&key))
                    {
                        Some(existing) => existing.1 = bind,
                        None => arguments.push((key, bind)),
                    }
                }
            }
            // A plain text/octet-stream body is the single unnamed argument.
            _ => arguments.push((
                String::new(),
                BindValue::Text(String::from_utf8_lossy(body).into_owned()),
            )),
        }
    }
    Ok(arguments)
}

/// `POST`/`PATCH`/`DELETE` on a table.
///
/// The statements run as one transaction on one session: the roles, the
/// current schema and the JWT claims are published exactly like on the read
/// path, `Prefer: tx=rollback` rolls the transaction back instead of
/// committing, and `Prefer: max-affected` fails the request (PGRST124) before
/// the commit.
async fn mutation(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    method: Method,
    body: Bytes,
) -> Result<Response, ApiError> {
    if !state.is_loaded() {
        return Err(ApiError::schema_cache_unavailable());
    }
    let generation = state.generation().await;
    let pairs = parse_query(raw_query.as_deref());
    let access_token = pairs
        .iter()
        .find(|(key, _)| key == "access_token")
        .and_then(|(_, value)| value.clone());
    let params = QueryParams::parse(
        &pairs
            .iter()
            .filter(|(key, _)| key != "access_token")
            .cloned()
            .collect::<Vec<_>>(),
    )?;

    let preferences = preferences(&headers);
    preferences.validate()?;

    let accept = header_value(&headers, header::ACCEPT);
    let media = media_type::negotiate(accept.as_deref(), &producible_media_types())?;
    let auth = authenticate(&generation, &headers, access_token.as_deref())?;
    let profile = schema_profile(&generation, &headers)?;

    let payload = match method {
        Method::POST | Method::PATCH => Some(parse_body(&body)?),
        _ => None,
    };
    let missing = preferences.missing.unwrap_or(Missing::ApplyDefaults);

    let (plan, location) = {
        let schema = generation.schema.as_ref();
        let relation = schema
            .relation(&profile, &table)
            .ok_or_else(|| ApiError::table_not_found(&profile, &table))?;
        let plan = match method {
            Method::POST => {
                let payload = payload.as_ref().expect("POST always has a payload");
                match preferences.resolution {
                    Some(resolution) => write::build_upsert(
                        schema,
                        relation,
                        &params,
                        payload,
                        write::UpsertOptions {
                            missing,
                            resolution,
                            on_conflict: params.on_conflict.as_deref(),
                        },
                        media.nulls_stripped(),
                    )?,
                    None => write::build_insert(
                        schema,
                        relation,
                        &params,
                        payload,
                        missing,
                        media.nulls_stripped(),
                    )?,
                }
            }
            Method::PATCH => write::build_update(
                schema,
                relation,
                &params,
                payload.as_ref().expect("PATCH always has a payload"),
                media.nulls_stripped(),
            )?,
            Method::DELETE => {
                write::build_delete(schema, relation, &params, media.nulls_stripped())?
            }
            other => {
                return Err(ApiError::unsupported_method(&format!("{other} /{table}")));
            }
        };
        let location = if matches!(plan.kind, MutationKind::Insert | MutationKind::Upsert) {
            location_header(&table, &plan.primary_key, plan.rows.first())
        } else {
            None
        };
        (plan, location)
    };

    let representation = preferences.representation == Some(Representation::Full);
    let rollback = preferences.transaction == Some(Transaction::Rollback);
    let max_affected = preferences
        .max_affected
        .filter(|_| preferences.handling == Some(Handling::Strict));
    let count = preferences.count;
    let role = auth.role.clone();
    let claims = JwtAuthenticator::claims_json(&auth);
    let jwt_context = generation.config.db.jwt_context;
    let schema_name = plan.schema.clone();

    let job: DbJob = Box::new(move |session: &mut dyn DbSession| {
        session.set_role(role.as_deref())?;
        session.set_current_schema(&schema_name)?;
        if jwt_context {
            session.set_context("request.jwt.claims", &claims)?;
        }
        session.begin()?;

        let mut outcome = QueryOutcome::default();
        match plan.kind {
            MutationKind::Insert | MutationKind::Upsert => {
                let statement = if plan.kind == MutationKind::Upsert {
                    sql::write::build_merge(
                        &plan.schema,
                        &plan.relation,
                        &plan.rows,
                        &plan.conflict_columns,
                        plan.update_on_conflict,
                    )?
                } else {
                    sql::write::build_insert(
                        &plan.schema,
                        &plan.relation,
                        &plan.table_columns,
                        &plan.rows,
                    )?
                };
                outcome.affected = match statement {
                    Some(statement) => session.execute(&statement)?.affected,
                    None => Some(0),
                };
                if representation {
                    // Oracle cannot stream `RETURNING` rows back, so the
                    // created rows are read through their primary key values.
                    let keys: Vec<Vec<BindValue>> =
                        plan.rows.iter().filter_map(|row| row.key.clone()).collect();
                    if !keys.is_empty() {
                        let select = sql::read::build_read_with_keys(
                            &plan.returning,
                            &plan.primary_key,
                            keys,
                        )?;
                        outcome.rows = session.fetch(&select)?.rows;
                    }
                }
            }
            MutationKind::Update => {
                if plan.columns.is_empty() {
                    outcome.affected = Some(0);
                } else {
                    let rowids = session.fetch(&sql::read::build_rowids(&plan.target)?)?.rows;
                    if rowids.is_empty() {
                        outcome.affected = Some(0);
                    } else {
                        let update = sql::write::build_update(
                            &plan.schema,
                            &plan.relation,
                            &plan.columns,
                            &plan.values,
                            &rowids,
                        )?;
                        outcome.affected = session.execute(&update)?.affected;
                        if representation {
                            let select =
                                sql::read::build_read_with_rowids(&plan.returning, &rowids)?;
                            outcome.rows = session.fetch(&select)?.rows;
                        }
                    }
                }
            }
            MutationKind::Delete => {
                let rowids = session.fetch(&sql::read::build_rowids(&plan.target)?)?.rows;
                if rowids.is_empty() {
                    outcome.affected = Some(0);
                } else {
                    if representation {
                        let select = sql::read::build_read_with_rowids(&plan.returning, &rowids)?;
                        outcome.rows = session.fetch(&select)?.rows;
                    }
                    let delete = sql::write::build_delete(&plan.schema, &plan.relation, &rowids)?;
                    outcome.affected = session.execute(&delete)?.affected;
                }
            }
        }

        if let (Some(limit), Some(affected)) = (max_affected, outcome.affected)
            && affected > limit
        {
            return Err(ApiError::max_affected_exceeded(affected));
        }
        if rollback {
            session.rollback()?;
        } else {
            session.commit()?;
        }
        Ok(outcome)
    });

    let outcome = generation.db.run(job).await?;
    respond_mutation(
        method,
        media,
        outcome,
        count,
        preferences,
        representation,
        location,
    )
}

fn respond_mutation(
    method: Method,
    media: MediaType,
    outcome: QueryOutcome,
    count: Option<CountKind>,
    preferences: Preferences,
    representation: bool,
    location: Option<String>,
) -> Result<Response, ApiError> {
    let affected = outcome.affected;
    let returned = outcome.rows.len();
    let body = if representation {
        let mut rows = outcome.rows;
        if media.is_singular() {
            match rows.len() {
                1 => rows.remove(0),
                count => return Err(ApiError::singularity(count)),
            }
        } else {
            format!("[{}]", rows.join(","))
        }
    } else {
        String::new()
    };

    let created = method == Method::POST;
    let status = if created {
        StatusCode::CREATED
    } else if representation {
        StatusCode::OK
    } else {
        StatusCode::NO_CONTENT
    };

    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    if representation {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&media.content_type())
                .unwrap_or_else(|_| HeaderValue::from_static("application/json; charset=utf-8")),
        );
    }
    if let Some(location) = location
        && let Ok(value) = HeaderValue::from_str(&location)
    {
        headers.insert(header::LOCATION, value);
    }
    if let Some(applied) = preferences.applied_header()
        && let Ok(value) = HeaderValue::from_str(&applied)
    {
        headers.insert("Preference-Applied", value);
    }
    // Mutations always report a `Content-Range`, like PostgREST does
    // (`Response.hs`): `POST`/`DELETE` have no range left (`*`), `PATCH` reports
    // the range of the rows it changed.
    let affected = affected.unwrap_or(returned as u64);
    let content_range = mutation_content_range(&method, affected, count.is_some());
    if let Ok(value) = HeaderValue::from_str(&content_range) {
        headers.insert("Content-Range", value);
    }
    headers.insert(
        "Vary",
        HeaderValue::from_static("Accept, Accept-Profile, Content-Profile, Prefer"),
    );
    Ok(response)
}

/// `Content-Range` of a mutation, following PostgREST's `Response.hs` calls to
/// `RangeQuery.contentRangeH`:
///
/// * `POST`/`DELETE` → `*/N` (or `*/*` without `Prefer: count`), the changed
///   rows are not part of the resource any more;
/// * `PATCH` → `0-(n-1)/N` (`0-(n-1)/*` without a count), the range the
///   response covers.
fn mutation_content_range(method: &Method, affected: u64, counted: bool) -> String {
    let total = if counted {
        affected.to_string()
    } else {
        "*".to_string()
    };
    let range = match *method {
        Method::PATCH if affected > 0 => format!("0-{}", affected - 1),
        _ => "*".to_string(),
    };
    format!("{range}/{total}")
}

/// Characters escaped in a `Location` value: the URL query component set.
const LOCATION_ESCAPE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'&')
    .add(b'=')
    .add(b'?')
    .add(b'+')
    .add(b'%');

/// `Location: /todos?id=eq.1` for the first created row, when its primary key
/// values came from the payload.
fn location_header(table: &str, primary_key: &[String], row: Option<&InsertRow>) -> Option<String> {
    let key = row?.key.as_ref()?;
    if key.len() != primary_key.len() {
        return None;
    }
    let mut parts = Vec::with_capacity(key.len());
    for (column, value) in primary_key.iter().zip(key.iter()) {
        let rendered = match value {
            BindValue::Text(text) => text.clone(),
            BindValue::Number(number) => number.clone(),
            BindValue::Bool(flag) => flag.to_string(),
            BindValue::Null | BindValue::Bytes(_) => return None,
        };
        parts.push(format!(
            "{}={}",
            column.to_lowercase(),
            utf8_percent_encode(&format!("eq.{rendered}"), LOCATION_ESCAPE)
        ));
    }
    Some(format!("/{table}?{}", parts.join("&")))
}

fn parse_body(body: &Bytes) -> Result<serde_json::Value, ApiError> {
    if body.is_empty() {
        return Err(ApiError::invalid_body("Empty or invalid json"));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::invalid_body("Empty or invalid json"))
}

/// `GET /_QUERIES/{location}/{name}`: runs a user-defined read script.
///
/// The script runs on the same session setup as the table routes — role,
/// current schema and (optionally) the JWT claims — so VPD/RLS and database
/// grants still bound what it can see. `queries-scripts` is enforced by
/// [`Queries::resolve`] before the file is even opened.
async fn query_script(
    State(state): State<Arc<AppState>>,
    Path((location, name)): Path<(String, String)>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, ApiError> {
    if !matches!(method, Method::GET | Method::HEAD) {
        return Err(ApiError::unsupported_method(&format!(
            "{method} /_QUERIES/{location}/{name}"
        )));
    }
    let generation = state.generation().await;
    let pairs = parse_query(raw_query.as_deref());
    let access_token = pairs
        .iter()
        .find(|(key, _)| key == "access_token")
        .and_then(|(_, value)| value.clone());
    let auth = authenticate(&generation, &headers, access_token.as_deref())?;
    let profile = schema_profile(&generation, &headers)?;
    let script = generation.queries.resolve(&location, &name)?;
    let query = script.render(&pairs, generation.config.db.max_rows)?;

    let role = auth.role.clone();
    let claims = JwtAuthenticator::claims_json(&auth);
    let jwt_context = generation.config.db.jwt_context;
    let job: DbJob = Box::new(move |session: &mut dyn DbSession| {
        session.set_role(role.as_deref())?;
        session.set_current_schema(&profile)?;
        if jwt_context {
            session.set_context("request.jwt.claims", &claims)?;
        }
        session.begin()?;
        let outcome = session.fetch(&query)?;
        session.commit()?;
        Ok(outcome)
    });

    let outcome = generation.db.run(job).await?;
    respond_script(outcome, method == Method::HEAD)
}

/// The script's rows are already JSON documents (one per row, from its
/// `pgrst_json` column), so the response is the same array the read path emits.
/// A row that is not a JSON document means the script does not follow that
/// contract, and is reported instead of streaming a malformed body.
fn respond_script(outcome: QueryOutcome, head: bool) -> Result<Response, ApiError> {
    let mut documents = Vec::with_capacity(outcome.rows.len());
    for row in &outcome.rows {
        let document: serde_json::Value = serde_json::from_str(row).map_err(|_| {
            ApiError::script_invalid(
                "Invalid query script output",
                "The script must return one JSON document per row in a pgrst_json column.",
            )
        })?;
        documents.push(document);
    }
    let body = if head {
        String::new()
    } else {
        serde_json::Value::Array(documents).to_string()
    };
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    Ok(response)
}

/// `POST /_reload`: builds the next generation and swaps it in.
///
/// Guarded by `server-reload-token` (header `X-OREST-Reload-Token`) rather than
/// a signal, because Windows has no SIGHUP; when no token is configured the
/// endpoint does not exist.
async fn reload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, ApiError> {
    if method != Method::POST {
        return Err(ApiError::unsupported_method(&format!("{method} /_reload")));
    }
    state.authorize_reload(&headers).await?;
    let report = state.reload().await?;
    let body = serde_json::to_vec(&report).unwrap_or_default();
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    Ok(response)
}

async fn options() -> Result<Response, ApiError> {
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.headers_mut().insert(
        header::ALLOW,
        HeaderValue::from_static("GET, HEAD, POST, PATCH, PUT, DELETE, OPTIONS"),
    );
    Ok(response)
}
async fn not_found() -> ApiError {
    ApiError::invalid_resource_path()
}

fn producible_media_types() -> Vec<MediaType> {
    vec![
        MediaType::ApplicationJson,
        MediaType::VndSingularJson {
            nulls_stripped: false,
        },
        MediaType::VndArrayJsonStrip,
    ]
}

fn respond_read(
    media: MediaType,
    outcome: QueryOutcome,
    range: RangeQuery,
    preferences: Preferences,
    head: bool,
) -> Result<Response, ApiError> {
    let total = outcome.total.map(|total| total.max(0) as u64);
    // An offset past the (known) end of the table can never be satisfied. Note
    // that an offset *at* the end is a valid empty page, like in PostgREST.
    if let Some(total) = total
        && range.offset > total
    {
        return Err(ApiError::invalid_range(format!(
            "An offset of {} was requested, but there are only {} rows.",
            range.offset, total
        )));
    }

    let mut rows = outcome.rows;
    let body = if media.is_singular() {
        match rows.len() {
            1 => rows.remove(0),
            count => return Err(ApiError::singularity(count)),
        }
    } else {
        format!("[{}]", rows.join(","))
    };

    let returned = if media.is_singular() { 1 } else { rows.len() };
    let status = range.status(total, returned);
    let mut response = Response::new(Body::from(if head { String::new() } else { body }));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&media.content_type())
            .unwrap_or_else(|_| HeaderValue::from_static("application/json; charset=utf-8")),
    );
    // Always present, like PostgREST: without `Prefer: count` the total part is
    // `*`.
    if let Ok(value) = HeaderValue::from_str(&range.to_content_range(total, returned)) {
        headers.insert("Content-Range", value);
    }
    if let Some(applied) = preferences.applied_header() {
        if let Ok(value) = HeaderValue::from_str(&applied) {
            headers.insert("Preference-Applied", value);
        }
    }
    headers.insert(
        "Vary",
        HeaderValue::from_static("Accept, Accept-Profile, Content-Profile, Prefer"),
    );
    Ok(response)
}

fn preferences(headers: &HeaderMap) -> Preferences {
    let values: Vec<String> = headers
        .get_all("prefer")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_string)
        .collect();
    Preferences::from_header_values(
        &values,
        true,
        &[CountKind::Exact, CountKind::Planned, CountKind::Estimated],
    )
}

fn schema_profile(generation: &Generation, headers: &HeaderMap) -> Result<String, ApiError> {
    let requested = header_value(headers, "accept-profile")
        .or_else(|| header_value(headers, "content-profile"));
    let exposed = &generation.config.db.schemas;
    let default = exposed
        .first()
        .cloned()
        .ok_or_else(|| ApiError::unacceptable_schema("", exposed))?;
    match requested {
        None => Ok(default),
        Some(profile) => {
            let matched = exposed
                .iter()
                .find(|schema| schema.eq_ignore_ascii_case(profile.trim()))
                .cloned();
            matched.ok_or_else(|| ApiError::unacceptable_schema(&profile, exposed))
        }
    }
}

fn request_range(params: &QueryParams, headers: &HeaderMap) -> Result<RangeQuery, ApiError> {
    let mut range = params.range_for(&[]).unwrap_or_default();
    if let Some(value) = header_value(headers, header::RANGE) {
        if let Some(from_header) = RangeQuery::from_header(&value)? {
            range = range.intersect(from_header);
        }
    }
    Ok(range)
}

fn authenticate(
    generation: &Generation,
    headers: &HeaderMap,
    access_token: Option<&str>,
) -> Result<AuthContext, ApiError> {
    let token = JwtAuthenticator::token_from(headers, access_token);
    generation
        .auth
        .authenticate(token.as_deref(), generation.config.db.anon_role.as_deref())
}

fn header_value(
    headers: &HeaderMap,
    name: impl axum::http::header::AsHeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Parses the raw query string, keeping duplicate keys, order and the
/// distinction between `?a=` and `?a`.
pub fn parse_query(raw: Option<&str>) -> Vec<(String, Option<String>)> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (decode_form(key), Some(decode_form(value))),
            None => (decode_form(pair), None),
        })
        .collect()
}

fn decode_form(value: &str) -> String {
    // Query strings use `+` for spaces, like PostgREST's
    // `parseQueryReplacePlus True`.
    percent_decode_str(&value.replace('+', " "))
        .decode_utf8_lossy()
        .into_owned()
}

/// `Handling::Lenient` is the default; exported for tests and for the
/// mutation paths that will need it.
pub fn default_handling() -> Handling {
    Handling::Lenient
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_query_string_pairs() {
        let pairs = parse_query(Some("select=id,name&id=eq.1&empty=&flag"));
        assert_eq!(pairs[0].0, "select");
        assert_eq!(pairs[0].1.as_deref(), Some("id,name"));
        assert_eq!(pairs[2].0, "empty");
        assert_eq!(pairs[2].1.as_deref(), Some(""));
        assert_eq!(pairs[3].0, "flag");
        assert_eq!(pairs[3].1, None);
    }

    #[test]
    fn decodes_percent_encoding_and_plus() {
        let pairs = parse_query(Some("name=like.a%20b+c"));
        assert_eq!(pairs[0].1.as_deref(), Some("like.a b c"));
    }
}
