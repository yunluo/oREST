//! HTTP layer: routing, content negotiation, and the read path.

use std::collections::HashMap;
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
use crate::config::{AppConfig, AuthConfig, DbConfig, OpenApiMode, QueriesConfig, ServerConfig};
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

/// One immutable generation of one database.
///
/// A reload builds a complete new generation — configuration, authenticator,
/// schema cache, query scripts and connection pool — and swaps it in with a
/// single write. A request takes one `Arc<Generation>` when it starts and uses
/// it until its response is rendered, so a swap never changes the data
/// underneath an in-flight request: the old generation (and its pool) is
/// released when the last request holding it finishes. A generation that fails
/// to build is dropped before the swap, so the previous one keeps serving.
pub struct Generation {
    /// This database's URL prefix (lowercase), used by the OpenAPI document.
    pub name: Arc<str>,
    /// Process-level values (host, port, CORS, tokens, OpenAPI mode). The
    /// same `ServerConfig` is shared by every database of a generation round.
    pub server: Arc<ServerConfig>,
    /// This database's own settings.
    pub db_config: Arc<DbConfig>,
    pub auth: Arc<JwtAuthenticator>,
    pub schema: Arc<SchemaCache>,
    pub queries: Arc<Queries>,
    pub db: Arc<dyn Database>,
}

/// One database as handed to [`AppState::new`] (tests, and the startup path).
pub struct DbParts {
    pub name: String,
    pub db: DbConfig,
    pub schema: SchemaCache,
    pub database: Arc<dyn Database>,
    /// Whether the schema cache was loaded successfully.
    pub schema_loaded: bool,
}

/// The process-level state inputs, as handed to [`AppState::new`].
pub struct ProcessParts {
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub queries: QueriesConfig,
    /// Configuration file a reload re-reads; `None` means the environment.
    pub config_path: Option<PathBuf>,
    pub databases: Vec<DbParts>,
}

/// One database: a generation of its own behind the process-level
/// authentication and query scripts.
pub struct NamedDb {
    generation: RwLock<Arc<Generation>>,
    /// `false` until this database's schema cache could be loaded at least
    /// once; its routes report PGRST002/503 while it is false.
    schema_loaded: AtomicBool,
    /// Monotonic counter, reported by `/_reload` and logged.
    generations: AtomicU64,
}

impl NamedDb {
    fn new(generation: Generation, schema_loaded: bool) -> Arc<Self> {
        Arc::new(Self {
            generation: RwLock::new(Arc::new(generation)),
            schema_loaded: AtomicBool::new(schema_loaded),
            generations: AtomicU64::new(u64::from(schema_loaded)),
        })
    }

    /// The generation a request runs on. Cloning the `Arc` here is what keeps
    /// the old generation alive for the whole request across a reload.
    async fn generation(&self) -> Arc<Generation> {
        self.generation.read().await.clone()
    }

    fn is_loaded(&self) -> bool {
        self.schema_loaded.load(Ordering::Relaxed)
    }

    async fn set_generation(&self, generation: Generation) -> u64 {
        *self.generation.write().await = Arc::new(generation);
        self.schema_loaded.store(true, Ordering::Relaxed);
        self.generations.fetch_add(1, Ordering::Relaxed) + 1
    }
}

pub struct AppState {
    /// Process-level server values. CORS is attached to the router at
    /// startup, so it is not reloadable; the same is true for the port.
    server: Arc<ServerConfig>,
    /// Every database, keyed by their lowercase prefix.
    databases: RwLock<HashMap<String, Arc<NamedDb>>>,
    /// Serialises reloads, so two triggers cannot build generations at once.
    reload: tokio::sync::Mutex<()>,
    config_path: Option<PathBuf>,
}

impl AppState {
    /// Builds a state from already-resolved parts (tests, and the successful
    /// path of [`AppState::start`]).
    pub fn new(parts: ProcessParts) -> Arc<Self> {
        let auth = Arc::new(JwtAuthenticator::from_config(&parts.auth));
        let queries = Arc::new(Queries::load(
            &parts.queries,
            parts.auth.jwt_secret.as_deref(),
        ));
        let server = Arc::new(parts.server);
        let mut databases = HashMap::new();
        for db in parts.databases {
            let name: Arc<str> = Arc::from(db.name.to_ascii_lowercase().as_str());
            let generation = Generation {
                name: name.clone(),
                server: server.clone(),
                db_config: Arc::new(db.db),
                auth: auth.clone(),
                schema: Arc::new(db.schema),
                queries: queries.clone(),
                db: db.database,
            };
            databases.insert(name.to_string(), NamedDb::new(generation, db.schema_loaded));
        }
        Arc::new(Self {
            server,
            databases: RwLock::new(databases),
            reload: tokio::sync::Mutex::new(()),
            config_path: parts.config_path,
        })
    }

    /// Builds the first generations. A database that cannot be read still
    /// gets a fallback generation (serving PGRST002) and keeps retrying in
    /// the background, which is also how a database that comes up later is
    /// picked up.
    pub async fn start(config: AppConfig, config_path: Option<PathBuf>) -> Arc<Self> {
        crate::error::set_verbose_errors(config.verbose_errors);
        let auth = Arc::new(JwtAuthenticator::from_config(&config.auth));
        let queries = Arc::new(Queries::load(
            &config.queries,
            config.auth.jwt_secret.as_deref(),
        ));
        let server = Arc::new(config.server);
        let state = Arc::new(Self {
            server: server.clone(),
            databases: RwLock::new(HashMap::new()),
            reload: tokio::sync::Mutex::new(()),
            config_path,
        });
        for named in &config.databases {
            let name = named.name.clone();
            let db_config = Arc::new(named.db.clone());
            match build_database(&db_config).await {
                Ok((database, schema)) => {
                    tracing::info!(
                        db = %name,
                        relations = schema.relations().count(),
                        routines = schema.routines().count(),
                        "schema cache loaded"
                    );
                    let generation = Generation {
                        name: name.clone().into(),
                        server: server.clone(),
                        db_config: db_config.clone(),
                        auth: auth.clone(),
                        schema: Arc::new(schema),
                        queries: queries.clone(),
                        db: database,
                    };
                    state
                        .databases
                        .write()
                        .await
                        .insert(name, NamedDb::new(generation, true));
                }
                Err(error) => {
                    tracing::error!(
                        db = %name,
                        %error,
                        "could not load the schema cache; serving PGRST002 and retrying in the background"
                    );
                    let generation = Generation {
                        name: name.clone().into(),
                        server: server.clone(),
                        db_config: db_config.clone(),
                        auth: auth.clone(),
                        schema: Arc::new(SchemaCache::new(
                            named.db.schemas.clone(),
                            named.db.identifier_case,
                        )),
                        queries: queries.clone(),
                        db: Arc::new(UnavailableDatabase),
                    };
                    state
                        .databases
                        .write()
                        .await
                        .insert(name.clone(), NamedDb::new(generation, false));
                    spawn_named_retry(state.clone(), name);
                }
            }
        }
        state
    }

    /// The named database for a URL prefix, or `None` for an unknown name.
    pub async fn database(&self, name: &str) -> Option<Arc<NamedDb>> {
        self.databases
            .read()
            .await
            .get(&name.to_ascii_lowercase())
            .cloned()
    }

    /// The process-level server values (host, port, CORS, tokens).
    pub fn server(&self) -> &Arc<ServerConfig> {
        &self.server
    }

    /// CORS is attached to the router at startup, so it is not reloadable.
    pub fn cors_origins(&self) -> Vec<String> {
        self.server.cors_allowed_origins.clone()
    }

    /// Checks the `X-OREST-Reload-Token` header against `server.reload-token`.
    /// Without a configured token the endpoint does not exist.
    pub async fn authorize_reload(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let Some(expected) = self.server.reload_token.as_deref() else {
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

    /// Builds the next generations and swaps them in, one database at a time.
    ///
    /// The configuration file is re-read first; a database whose rebuild fails
    /// keeps its previous generation and is reported in the `failed` list,
    /// while every other database moves forward. Databases removed from the
    /// configuration stop being served immediately.
    pub async fn reload(&self) -> Result<ReloadReport, ApiError> {
        let _serialised = self.reload.lock().await;
        let config = AppConfig::load(self.config_path.as_deref())
            .map_err(|error| ApiError::reload_failed(format!("{error}")))?;
        crate::error::set_verbose_errors(config.verbose_errors);
        let auth = Arc::new(JwtAuthenticator::from_config(&config.auth));
        let queries = Arc::new(Queries::load(
            &config.queries,
            config.auth.jwt_secret.as_deref(),
        ));
        let server = Arc::new(config.server.clone());

        let mut report = ReloadReport {
            databases: Vec::new(),
            failed: Vec::new(),
        };
        for named in &config.databases {
            let db_config = Arc::new(named.db.clone());
            let built = build_database(&db_config).await;
            let generation = match built {
                Ok((database, schema)) => Generation {
                    name: named.name.clone().into(),
                    server: server.clone(),
                    db_config: db_config.clone(),
                    auth: auth.clone(),
                    schema: Arc::new(schema),
                    queries: queries.clone(),
                    db: database,
                },
                Err(error) => {
                    tracing::error!(db = %named.name, %error, "could not rebuild the database");
                    report.failed.push(named.name.clone());
                    continue;
                }
            };
            let relations = generation.schema.relations().count();
            let routines = generation.schema.routines().count();
            let known = self.databases.read().await.get(&named.name).cloned();
            let generation_number = match known {
                Some(entry) => entry.set_generation(generation).await,
                None => {
                    let entry = NamedDb::new(generation, true);
                    let generation_number = entry.generations.load(Ordering::Relaxed);
                    self.databases
                        .write()
                        .await
                        .insert(named.name.clone(), entry);
                    generation_number
                }
            };
            tracing::info!(
                db = %named.name,
                generation = generation_number,
                relations,
                routines,
                "reloaded"
            );
            report.databases.push(NamedReload {
                name: named.name.clone(),
                generation: generation_number,
                relations,
                routines,
            });
        }

        // Databases removed from the configuration stop being served; the
        // last generation holding their pool is dropped with the registry.
        let keep: Vec<String> = config
            .databases
            .iter()
            .map(|named| named.name.clone())
            .collect();
        self.databases
            .write()
            .await
            .retain(|name, _| keep.contains(name));
        Ok(report)
    }

    /// Rebuilds one database, reading the configuration file first. Used by
    /// the startup retry loop for a database that was not reachable then.
    pub async fn reload_database(&self, name: &str) -> Result<NamedReload, ApiError> {
        // Serialised with `POST /_reload`, so the two paths cannot swap a
        // generation while the other is still building one.
        let _serialised = self.reload.lock().await;
        let config = AppConfig::load(self.config_path.as_deref())
            .map_err(|error| ApiError::reload_failed(format!("{error}")))?;
        crate::error::set_verbose_errors(config.verbose_errors);
        let db = config
            .databases
            .iter()
            .find(|named| named.name == name)
            .map(|named| named.db.clone())
            .ok_or_else(ApiError::invalid_resource_path)?;
        let generation = build_generation(&config, &db, name).await?;
        let relations = generation.schema.relations().count();
        let routines = generation.schema.routines().count();
        let entry = self
            .databases
            .read()
            .await
            .get(name)
            .cloned()
            .ok_or_else(ApiError::invalid_resource_path)?;
        let generation_number = entry.set_generation(generation).await;
        tracing::info!(
            db = %name,
            generation = generation_number,
            relations,
            routines,
            "reloaded"
        );
        Ok(NamedReload {
            name: name.to_string(),
            generation: generation_number,
            relations,
            routines,
        })
    }
}

/// Builds one database's generation from the process configuration and its
/// own `[db.<name>]` settings. The caller passes the database's URL prefix so
/// the generation's OpenAPI document keeps its `servers[0].url` (`/{name}`).
async fn build_generation(
    config: &AppConfig,
    db: &crate::config::DbConfig,
    name: &str,
) -> Result<Generation, ApiError> {
    let auth = Arc::new(JwtAuthenticator::from_config(&config.auth));
    let queries = Arc::new(Queries::load(
        &config.queries,
        config.auth.jwt_secret.as_deref(),
    ));
    let server = Arc::new(config.server.clone());
    let db_config = Arc::new(db.clone());
    let (database, schema) = build_database(&db_config).await?;
    Ok(Generation {
        name: Arc::from(name),
        server,
        db_config,
        auth,
        schema: Arc::new(schema),
        queries,
        db: database,
    })
}

/// Result of a reload, returned by `POST /_reload`.
#[derive(Debug, Clone, Serialize)]
pub struct ReloadReport {
    /// Per-database reports for the databases that moved forward.
    pub databases: Vec<NamedReload>,
    /// Databases whose rebuild failed; they keep serving the previous
    /// generation.
    pub failed: Vec<String>,
}

/// One database's reload result.
#[derive(Debug, Clone, Serialize)]
pub struct NamedReload {
    pub name: String,
    pub generation: u64,
    pub relations: usize,
    pub routines: usize,
}

/// Keeps rebuilding one database until its schema cache can be loaded. If the
/// database disappears from the configuration, the loop keeps trying but its
/// swaps reach a registry entry that is no longer published — log noise only,
/// nothing is served from it.
fn spawn_named_retry(state: Arc<AppState>, name: String) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SCHEMA_RETRY_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            match state.reload_database(&name).await {
                Ok(report) => {
                    tracing::info!(
                        db = %name,
                        generation = report.generation,
                        relations = report.relations,
                        "schema cache loaded after retrying"
                    );
                    break;
                }
                Err(error) => {
                    tracing::warn!(db = %name, %error, "the schema cache still cannot be loaded")
                }
            }
        }
    });
}

/// Opens a pool and loads a fresh schema cache.
#[cfg(feature = "oracle")]
async fn build_database(
    db_config: &Arc<DbConfig>,
) -> Result<(Arc<dyn Database>, SchemaCache), ApiError> {
    let database = Arc::new(crate::db::oracle::OracleDatabase::connect(db_config)?);
    let schema = database
        .load_schema(&db_config.schemas, db_config.identifier_case)
        .await?;
    let database: Arc<dyn Database> = database;
    Ok((database, schema))
}

/// Without the driver there is nothing to load: the server stays usable offline
/// with an empty cache, and every statement reports PGRST002.
#[cfg(not(feature = "oracle"))]
async fn build_database(
    db_config: &Arc<DbConfig>,
) -> Result<(Arc<dyn Database>, SchemaCache), ApiError> {
    Ok((
        Arc::new(UnavailableDatabase),
        SchemaCache::new(db_config.schemas.clone(), db_config.identifier_case),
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
        .route("/_reload", any(reload))
        // `/{db}` alone is the database's OpenAPI document; everything deeper
        // dispatches into the shared handlers of that database.
        .route("/{db}", get(db_root).head(db_root))
        .route("/{db}/{*rest}", any(prefixed))
        .fallback(not_found)
        // The default span records the full URI, query string included. oREST
        // can accept `?access_token=` when `allow-query-token` is on, and that
        // token is a bearer credential: at `log-level=debug` it would otherwise
        // land in the access log, which is enough to impersonate its owner.
        // Build the span with a redacted URI instead.
        .layer(
            tower_http::trace::TraceLayer::new_for_http().make_span_with(
                |request: &axum::http::Request<_>| {
                    tracing::debug_span!(
                        "request",
                        method = %request.method(),
                        uri = %sanitized_uri(request.uri()),
                        version = ?request.version(),
                    )
                },
            ),
        )
        .layer(cors(&origins))
        .with_state(state)
}

/// Refuses a method that `disabled-methods` takes away from this generation.
/// `OPTIONS` always passes — it only serves CORS preflights and `Allow`.
fn check_disabled(generation: &Generation, method: &Method, path: &str) -> Result<(), ApiError> {
    if matches!(*method, Method::OPTIONS) {
        return Ok(());
    }
    if generation.db_config.disables_method(method.as_str()) {
        return Err(ApiError::unsupported_method(&format!("{method} {path}")));
    }
    Ok(())
}

/// The `db-pre-request` statement of a database, or `None` when unset.
fn pre_request_for(db_config: &DbConfig) -> Result<Option<sql::SqlQuery>, ApiError> {
    db_config
        .pre_request
        .as_deref()
        .map(crate::db::session::pre_request)
        .transpose()
}

/// `ANY /{db}/{*rest}`: dispatches into the shared handlers of one database.
async fn prefixed(
    State(state): State<Arc<AppState>>,
    Path((db, rest)): Path<(String, String)>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    method: Method,
    body: Bytes,
) -> Result<Response, ApiError> {
    let Some(named) = state.database(&db).await else {
        return Err(ApiError::invalid_resource_path());
    };
    if !named.is_loaded() {
        return Err(ApiError::schema_cache_unavailable());
    }
    let generation = named.generation().await;

    // `disabled-methods` is fail-close: the method is refused before any
    // dispatch, so neither the table path, `/rpc`, `/_QUERIES` nor the
    // OpenAPI document can be reached through it. `OPTIONS` always passes —
    // it only serves CORS preflights and `Allow`.
    check_disabled(&generation, &method, &format!("/{db}/{rest}"))?;

    let segments: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
    match segments.as_slice() {
        // A trailing slash is the same document as `/{db}` alone, with the
        // same method rules (GET/HEAD only).
        [] => {
            if !matches!(method, Method::GET | Method::HEAD) {
                return Err(ApiError::unsupported_method(&format!("{method} /{db}/")));
            }
            root_on(&generation, raw_query, headers).await
        }
        [table] => match method {
            Method::GET | Method::HEAD => {
                table_read_on(generation, (*table).to_string(), raw_query, headers, method).await
            }
            Method::POST | Method::PATCH | Method::PUT | Method::DELETE => {
                mutation_on(
                    generation,
                    (*table).to_string(),
                    raw_query,
                    headers,
                    method,
                    body,
                )
                .await
            }
            // `OPTIONS` never reaches here: the CORS layer answers every
            // OPTIONS request (preflight or not) before the router runs.
            _ => Err(ApiError::unsupported_method(&format!(
                "{method} /{db}/{table}"
            ))),
        },
        ["rpc", name] => {
            if !matches!(method, Method::GET | Method::HEAD | Method::POST) {
                return Err(ApiError::unsupported_method(&format!(
                    "{method} /{db}/rpc/{name}"
                )));
            }
            rpc_on(
                generation,
                (*name).to_string(),
                raw_query,
                headers,
                method,
                body,
            )
            .await
        }
        ["_QUERIES", location, name] => {
            if !matches!(method, Method::GET | Method::HEAD) {
                return Err(ApiError::unsupported_method(&format!(
                    "{method} /{db}/_QUERIES/{location}/{name}"
                )));
            }
            query_script_on(
                generation,
                (*location).to_string(),
                (*name).to_string(),
                raw_query,
                headers,
                method,
            )
            .await
        }
        _ => Err(ApiError::invalid_resource_path()),
    }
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

/// Renders a URI for logging with every `access_token` value replaced by
/// `***`. The path and the rest of the query string are kept for debugging,
/// but the credential itself never reaches the log. The match is
/// case-insensitive and therefore wider than the exact-match parameter lookup
/// in the handlers: over-redacting a never-honored spelling is harmless,
/// under-redacting one would leak the credential.
fn sanitized_uri(uri: &axum::http::Uri) -> String {
    let path = uri.path();
    let Some(query) = uri.query() else {
        return path.to_string();
    };
    let redacted: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) if key.eq_ignore_ascii_case("access_token") => {
                format!("{key}=***")
            }
            _ => pair.to_string(),
        })
        .collect();
    format!("{path}?{}", redacted.join("&"))
}

/// `GET /{db}`: the database's OpenAPI document.
///
/// The document is generated from the schema cache, which is already filtered
/// by privileges, so the endpoint authenticates like every other one: with
/// anonymous access disabled a request without a token is a 401 (PGRST302)
/// instead of a schema listing.
async fn db_root(
    State(state): State<Arc<AppState>>,
    Path(db): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, ApiError> {
    let Some(named) = state.database(&db).await else {
        return Err(ApiError::invalid_resource_path());
    };
    if !named.is_loaded() {
        return Err(ApiError::schema_cache_unavailable());
    }
    let generation = named.generation().await;
    check_disabled(&generation, &method, &format!("/{db}"))?;
    root_on(&generation, raw_query, headers).await
}

/// The OpenAPI document of one generation.
async fn root_on(
    generation: &Arc<Generation>,
    raw_query: Option<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let pairs = parse_query(raw_query.as_deref());
    let access_token = query_access_token(&generation, &pairs)?;
    authenticate(generation, &headers, access_token.as_deref())?;

    if matches!(generation.server.openapi_mode, OpenApiMode::Disabled) {
        return Err(ApiError::openapi_disabled());
    }
    let document = crate::openapi::document(
        generation.schema.as_ref(),
        generation.queries.as_ref(),
        env!("CARGO_PKG_VERSION"),
        &format!("/{}", generation.name),
        &generation.db_config,
    );

    let body = serde_json::to_vec(&document).unwrap_or_default();
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/openapi+json; charset=utf-8"),
    );
    Ok(response)
}

/// The read path on one database generation.
async fn table_read_on(
    generation: Arc<Generation>,
    table: String,
    raw_query: Option<String>,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, ApiError> {
    let pairs = parse_query(raw_query.as_deref());
    let access_token = query_access_token(&generation, &pairs)?;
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
            generation.db_config.max_rows,
        )?;
        let schema_name = plan.schema.clone();
        (plan, schema_name)
    };

    let query = sql::build_read(&plan)?;
    let pre_request = pre_request_for(&generation.db_config)?;
    let role = auth.role.clone();
    let claims = JwtAuthenticator::claims_json(&auth);
    let jwt_context = generation.db_config.jwt_context;
    let job: DbJob = Box::new(move |session: &mut dyn DbSession| {
        session.set_role(role.as_deref())?;
        session.set_current_schema(&schema_name)?;
        if jwt_context {
            session.set_context("request.jwt.claims", &claims)?;
        }
        session.begin()?;
        if let Some(pre_request) = &pre_request {
            session.execute(pre_request)?;
        }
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
/// The RPC path on one database generation.
async fn rpc_on(
    generation: Arc<Generation>,
    name: String,
    raw_query: Option<String>,
    headers: HeaderMap,
    method: Method,
    body: Bytes,
) -> Result<Response, ApiError> {
    let preferences = preferences(&headers);
    preferences.validate()?;
    let accept = header_value(&headers, header::ACCEPT);
    let media = media_type::negotiate(accept.as_deref(), &producible_media_types())?;

    let pairs = parse_query(raw_query.as_deref());
    let access_token = query_access_token(&generation, &pairs)?;
    let auth = authenticate(&generation, &headers, access_token.as_deref())?;
    let profile = schema_profile(&generation, &headers)?;
    let arguments = rpc_arguments(&pairs, &body)?;

    let routine = generation
        .schema
        .routine(&profile, &name)
        .ok_or_else(|| ApiError::no_rpc(&profile, &name))?
        .clone();
    let call = sql::rpc::build(&routine, &arguments, generation.schema.legacy())?;

    let role = auth.role.clone();
    let claims = JwtAuthenticator::claims_json(&auth);
    let jwt_context = generation.db_config.jwt_context;
    let pre_request = pre_request_for(&generation.db_config)?;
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
        if let Some(pre_request) = &pre_request {
            session.execute(pre_request)?;
        }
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
            // A JSON scalar (`"text"`, `42`, `true`, `[...]`) is still JSON:
            // bind its parsed value, not its raw text, so a string does not
            // arrive with the surrounding quotes.
            Ok(scalar) => arguments.push((String::new(), BindValue::from_json(&scalar))),
            // A plain text/octet-stream body is the single unnamed argument.
            Err(_) => arguments.push((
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
/// The write path on one database generation.
async fn mutation_on(
    generation: Arc<Generation>,
    table: String,
    raw_query: Option<String>,
    headers: HeaderMap,
    method: Method,
    body: Bytes,
) -> Result<Response, ApiError> {
    let pairs = parse_query(raw_query.as_deref());
    let access_token = query_access_token(&generation, &pairs)?;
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
            location_header(
                &generation.name,
                &table,
                &plan.primary_key,
                plan.rows.first(),
            )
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
    let jwt_context = generation.db_config.jwt_context;
    let pre_request = pre_request_for(&generation.db_config)?;
    let schema_name = plan.schema.clone();

    let job: DbJob = Box::new(move |session: &mut dyn DbSession| {
        session.set_role(role.as_deref())?;
        session.set_current_schema(&schema_name)?;
        if jwt_context {
            session.set_context("request.jwt.claims", &claims)?;
        }
        session.begin()?;
        if let Some(pre_request) = &pre_request {
            session.execute(pre_request)?;
        }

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

/// `Location: /<db>/todos?id=eq.1` for the first created row, when its primary
/// key values came from the payload. Every database is addressed through its
/// prefix, so the header carries it too.
fn location_header(
    db: &str,
    table: &str,
    primary_key: &[String],
    row: Option<&InsertRow>,
) -> Option<String> {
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
    Some(format!("/{db}/{table}?{}", parts.join("&")))
}

fn parse_body(body: &Bytes) -> Result<serde_json::Value, ApiError> {
    if body.is_empty() {
        return Err(ApiError::invalid_body("Empty or invalid json"));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::invalid_body("Empty or invalid json"))
}

/// `GET /{db}/_QUERIES/{location}/{name}`: runs a user-defined read script on
/// that database.
///
/// The script runs on the same session setup as the table routes — role,
/// current schema and (optionally) the JWT claims — so VPD/RLS and database
/// grants still bound what it can see. `queries-scripts` is enforced by
/// [`Queries::resolve`] before the file is even opened.
async fn query_script_on(
    generation: Arc<Generation>,
    location: String,
    name: String,
    raw_query: Option<String>,
    headers: HeaderMap,
    method: Method,
) -> Result<Response, ApiError> {
    if !matches!(method, Method::GET | Method::HEAD) {
        return Err(ApiError::unsupported_method(&format!(
            "{method} /_QUERIES/{location}/{name}"
        )));
    }
    let pairs = parse_query(raw_query.as_deref());
    let access_token = query_access_token(&generation, &pairs)?;
    let auth = authenticate(&generation, &headers, access_token.as_deref())?;
    let profile = schema_profile(&generation, &headers)?;
    let script = generation.queries.resolve(&location, &name)?;
    let query = script.render(
        &pairs,
        generation.db_config.max_rows,
        generation.schema.legacy(),
    )?;

    let role = auth.role.clone();
    let claims = JwtAuthenticator::claims_json(&auth);
    let jwt_context = generation.db_config.jwt_context;
    let pre_request = pre_request_for(&generation.db_config)?;
    let job: DbJob = Box::new(move |session: &mut dyn DbSession| {
        session.set_role(role.as_deref())?;
        session.set_current_schema(&profile)?;
        if jwt_context {
            session.set_context("request.jwt.claims", &claims)?;
        }
        session.begin()?;
        if let Some(pre_request) = &pre_request {
            session.execute(pre_request)?;
        }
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
    // Auth before the method check: an unconfigured token answers 404 for every
    // method, so the endpoint's existence is not revealed to anonymous callers.
    state.authorize_reload(&headers).await?;
    if method != Method::POST {
        return Err(ApiError::unsupported_method(&format!("{method} /_reload")));
    }
    let report = state.reload().await?;
    let body = serde_json::to_vec(&report).unwrap_or_default();
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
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
    let exposed = &generation.db_config.schemas;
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
        .authenticate(token.as_deref(), generation.db_config.anon_role.as_deref())
}

/// Extracts the `access_token` query parameter and validates it against the
/// `allow-query-token` switch (see [`JwtAuthenticator::query_access_token`]).
fn query_access_token(
    generation: &Generation,
    pairs: &[(String, Option<String>)],
) -> Result<Option<String>, ApiError> {
    let found = pairs
        .iter()
        .find(|(key, _)| key == "access_token")
        .and_then(|(_, value)| value.as_deref());
    generation
        .auth
        .query_access_token(found)
        .map(|token| token.map(str::to_string))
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

    #[test]
    fn access_token_is_redacted_from_logged_uris() {
        let uri: axum::http::Uri = "/main/todos?select=id&access_token=eyJhbGciOi.secret&id=eq.1"
            .parse()
            .unwrap();
        let logged = sanitized_uri(&uri);
        assert!(!logged.contains("eyJhbGciOi.secret"), "{logged}");
        assert!(logged.contains("access_token=***"), "{logged}");
        // The rest of the query string stays useful for debugging.
        assert!(logged.contains("select=id"), "{logged}");
        assert!(logged.contains("id=eq.1"), "{logged}");
    }

    #[test]
    fn sanitized_uri_keeps_paths_and_tokenless_queries() {
        let uri: axum::http::Uri = "/main/todos".parse().unwrap();
        assert_eq!(sanitized_uri(&uri), "/main/todos");

        let uri: axum::http::Uri = "/main/todos?select=id,name".parse().unwrap();
        assert_eq!(sanitized_uri(&uri), "/main/todos?select=id,name");

        // The key match is case-insensitive, and a token may sit mid-query.
        let uri: axum::http::Uri = "/m/t?ACCESS_TOKEN=abc&x=1".parse().unwrap();
        assert_eq!(sanitized_uri(&uri), "/m/t?ACCESS_TOKEN=***&x=1");
    }
}
