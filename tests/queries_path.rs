//! End-to-end tests for `/_QUERIES/{location}/{name}` (read-only query scripts)
//! and for the generation swap behind `POST /_reload`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use orest::config::{AppConfig, IdentifierCase, ScriptRule};
use orest::db::{Database, DbJob, DbSession, QueryOutcome};
use orest::error::ApiError;
use orest::queries::Queries;
use orest::schema::SchemaCache;
use orest::server::{AppParts, AppState, router};
use orest::sql::SqlQuery;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Recorder {
    calls: Arc<Mutex<Vec<(String, usize)>>>,
}

impl Recorder {
    fn queries(&self) -> Vec<(String, usize)> {
        self.calls.lock().unwrap().clone()
    }
}

struct FakeDatabase {
    recorder: Recorder,
    rows: Vec<String>,
}

#[async_trait::async_trait]
impl Database for FakeDatabase {
    async fn run(&self, job: DbJob) -> Result<QueryOutcome, ApiError> {
        let mut session = FakeSession {
            recorder: self.recorder.clone(),
            rows: self.rows.clone(),
        };
        job(&mut session)
    }
}

struct FakeSession {
    recorder: Recorder,
    rows: Vec<String>,
}

impl DbSession for FakeSession {
    fn fetch(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError> {
        self.recorder
            .calls
            .lock()
            .unwrap()
            .push((query.sql.clone(), query.binds.len()));
        Ok(QueryOutcome {
            rows: self.rows.clone(),
            total: None,
            affected: None,
        })
    }

    fn execute(&mut self, _query: &SqlQuery) -> Result<QueryOutcome, ApiError> {
        Ok(QueryOutcome {
            affected: Some(0),
            ..QueryOutcome::default()
        })
    }

    fn begin(&mut self) -> Result<(), ApiError> {
        Ok(())
    }

    fn commit(&mut self) -> Result<(), ApiError> {
        Ok(())
    }

    fn rollback(&mut self) -> Result<(), ApiError> {
        Ok(())
    }

    fn set_role(&mut self, _role: Option<&str>) -> Result<(), ApiError> {
        Ok(())
    }

    fn set_current_schema(&mut self, _schema: &str) -> Result<(), ApiError> {
        Ok(())
    }

    fn set_context(&mut self, _key: &str, _value: &str) -> Result<(), ApiError> {
        Ok(())
    }

    fn set_statement_timeout(&mut self, _millis: u64) -> Result<(), ApiError> {
        Ok(())
    }
}

/// A temporary directory that lives for the duration of one test; scripts are
/// written into it exactly like an operator would deploy them.
fn queries_dir(name: &str) -> PathBuf {
    let unique = format!(
        "orest-queries-{}-{name}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_script(dir: &Path, location: &str, name: &str, body: &str) {
    let location = dir.join(location);
    std::fs::create_dir_all(&location).unwrap();
    std::fs::write(location.join(format!("{name}.read.sql")), body).unwrap();
}

fn state(
    config_path: Option<PathBuf>,
    recorder: Recorder,
    configure: impl FnOnce(&mut AppConfig),
) -> Arc<AppState> {
    state_with_rows(
        config_path,
        recorder,
        vec![
            "{\"TITLE\":\"a\"}".to_string(),
            "{\"TITLE\":\"b\"}".to_string(),
        ],
        configure,
    )
}

fn state_with_rows(
    config_path: Option<PathBuf>,
    recorder: Recorder,
    rows: Vec<String>,
    configure: impl FnOnce(&mut AppConfig),
) -> Arc<AppState> {
    let mut config = AppConfig::default();
    config.db.schemas = vec!["API".to_string()];
    config.db.anon_role = Some("anon".to_string());
    config.auth.jwt_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    configure(&mut config);

    let queries = Queries::load(&config);
    AppState::new(AppParts {
        config,
        schema: SchemaCache::new(vec!["API".to_string()], IdentifierCase::Preserve),
        database: Arc::new(FakeDatabase { recorder, rows }),
        queries,
        schema_loaded: true,
        config_path,
    })
}

async fn send(state: Arc<AppState>, request: Request<Body>) -> (StatusCode, String) {
    let response = router(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn get(state: Arc<AppState>, uri: &str) -> (StatusCode, String) {
    send(
        state,
        Request::builder().uri(uri).body(Body::empty()).unwrap(),
    )
    .await
}

const ACTIVE: &str = r#"SELECT JSON_OBJECT('TITLE' VALUE "TITLE") AS "pgrst_json"
  FROM "API"."TODOS"
 WHERE "TITLE" = {{bind:title}}
 {{limit:page,size}}"#;

#[tokio::test]
async fn runs_a_read_script_with_bound_parameters() {
    let dir = queries_dir("bound");
    write_script(&dir, "reports", "active", ACTIVE);
    let recorder = Recorder::default();
    let state = state(None, recorder.clone(), |config| {
        config.queries.path = Some(dir.to_string_lossy().into_owned());
    });

    let (status, body) = get(
        state,
        "/_QUERIES/reports/active?title=1%20UNION%20SELECT%20password&page=2&size=2",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"[{"TITLE":"a"},{"TITLE":"b"}]"#);
    let calls = recorder.queries();
    assert_eq!(calls.len(), 1);
    let (sql, binds) = &calls[0];
    assert!(sql.contains("WHERE \"TITLE\" = :1"), "sql was {sql}");
    assert!(
        sql.contains("OFFSET 2 ROWS FETCH NEXT 2 ROWS ONLY"),
        "sql was {sql}"
    );
    assert!(!sql.contains("UNION"), "the value must stay out of the SQL");
    assert_eq!(*binds, 1);
}

/// A script that does not paginate itself is capped by an outer `FETCH`.
#[tokio::test]
async fn a_script_without_pagination_is_capped() {
    let dir = queries_dir("capped");
    write_script(
        &dir,
        "reports",
        "all",
        "SELECT JSON_OBJECT('TITLE' VALUE \"TITLE\") AS \"pgrst_json\" FROM \"API\".\"TODOS\"",
    );
    let recorder = Recorder::default();
    let state = state(None, recorder.clone(), |config| {
        config.queries.path = Some(dir.to_string_lossy().into_owned());
        config.db.max_rows = Some(5);
    });

    let (status, body) = get(state, "/_QUERIES/reports/all").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"[{"TITLE":"a"},{"TITLE":"b"}]"#);
    let calls = recorder.queries();
    assert!(
        calls[0]
            .0
            .contains("\"OREST_QUERY\" FETCH NEXT 5 ROWS ONLY")
    );
}

#[tokio::test]
async fn a_missing_parameter_is_a_400_and_never_reaches_the_database() {
    let dir = queries_dir("missing-param");
    write_script(&dir, "reports", "active", ACTIVE);
    let recorder = Recorder::default();
    let state = state(None, recorder.clone(), |config| {
        config.queries.path = Some(dir.to_string_lossy().into_owned());
    });

    let (status, body) = get(state, "/_QUERIES/reports/active").await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("PGRSTX02"), "body was {body}");
    assert!(body.contains("title"), "body was {body}");
    assert!(recorder.queries().is_empty());
}

#[tokio::test]
async fn unknown_scripts_and_path_traversal_are_404() {
    let dir = queries_dir("unknown");
    write_script(&dir, "reports", "active", ACTIVE);
    let state = state(None, Recorder::default(), |config| {
        config.queries.path = Some(dir.to_string_lossy().into_owned());
    });

    for uri in [
        "/_QUERIES/reports/missing",
        "/_QUERIES/other/active",
        "/_QUERIES/%2e%2e/active",
        "/_QUERIES/reports/..%5Cactive",
    ] {
        let (status, body) = get(state.clone(), uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "uri {uri} returned {body}");
        assert!(body.contains("PGRSTX01"), "uri {uri} body was {body}");
    }
}

#[tokio::test]
async fn only_get_and_head_are_allowed() {
    let dir = queries_dir("method");
    write_script(&dir, "reports", "active", ACTIVE);
    let state = state(None, Recorder::default(), |config| {
        config.queries.path = Some(dir.to_string_lossy().into_owned());
    });

    let (status, _) = send(
        state,
        Request::builder()
            .method("POST")
            .uri("/_QUERIES/reports/active?title=x")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn restricting_scripts_is_default_deny() {
    let dir = queries_dir("restrict");
    write_script(&dir, "reports", "active", ACTIVE);
    write_script(&dir, "reports", "hidden", ACTIVE);
    let state = state(None, Recorder::default(), |config| {
        config.queries.path = Some(dir.to_string_lossy().into_owned());
        config.queries.restrict = true;
        config.queries.scripts = vec![ScriptRule {
            location: "reports".to_string(),
            name: "active".to_string(),
        }];
    });

    let (status, body) = get(state.clone(), "/_QUERIES/reports/active?title=x").await;
    assert_eq!(status, StatusCode::OK, "body was {body}");

    let (status, body) = get(state.clone(), "/_QUERIES/reports/hidden?title=x").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("PGRSTX03"), "body was {body}");

    // The OpenAPI document lists only what the ACL allows.
    let (status, body) = get(state, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("/_QUERIES/reports/active"), "body was {body}");
    assert!(
        !body.contains("/_QUERIES/reports/hidden"),
        "body was {body}"
    );
}

#[tokio::test]
async fn editing_a_script_is_picked_up_without_a_restart() {
    let dir = queries_dir("edited");
    write_script(&dir, "reports", "active", ACTIVE);
    let recorder = Recorder::default();
    let state = state(None, recorder.clone(), |config| {
        config.queries.path = Some(dir.to_string_lossy().into_owned());
    });

    let (status, _) = get(state.clone(), "/_QUERIES/reports/active?title=x").await;
    assert_eq!(status, StatusCode::OK);

    write_script(
        &dir,
        "reports",
        "active",
        &ACTIVE.replace(
            "WHERE \"TITLE\" = {{bind:title}}",
            "WHERE \"ID\" = {{bind:title}}",
        ),
    );
    let (status, _) = get(state, "/_QUERIES/reports/active?title=1").await;
    assert_eq!(status, StatusCode::OK);

    let calls = recorder.queries();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].0.contains("\"ID\" = :1"), "sql was {}", calls[1].0);
}

#[tokio::test]
async fn a_broken_script_reports_a_400() {
    let dir = queries_dir("broken");
    write_script(&dir, "reports", "active", "SELECT {{.title}} FROM dual");
    let state = state(None, Recorder::default(), |config| {
        config.queries.path = Some(dir.to_string_lossy().into_owned());
    });

    let (status, body) = get(state, "/_QUERIES/reports/active?title=x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("PGRSTX02"), "body was {body}");
}

/// A script that does not return JSON documents violates the contract; the
/// server reports it instead of streaming a malformed body.
#[tokio::test]
async fn output_that_is_not_json_is_reported() {
    let dir = queries_dir("not-json");
    write_script(
        &dir,
        "reports",
        "plain",
        "SELECT \"TITLE\" AS \"pgrst_json\" FROM \"API\".\"TODOS\"",
    );
    let state = state_with_rows(
        None,
        Recorder::default(),
        vec!["not json".to_string()],
        |config| {
            config.queries.path = Some(dir.to_string_lossy().into_owned());
        },
    );

    let (status, body) = get(state, "/_QUERIES/reports/plain").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("PGRSTX02"), "body was {body}");
}

/// A configuration file a reload can re-read offline.
#[cfg(not(feature = "oracle"))]
fn config_file(dir: &Path, extra: &str) -> PathBuf {
    let path = dir.join("orest.conf");
    let queries = dir.to_string_lossy().replace('\\', "/");
    std::fs::write(
        &path,
        format!(
            "db-uri = \"oracle://api:secret@localhost:1521/orclpdb\"\n\
             db-schemas = \"API\"\n\
             db-anon-role = \"anon\"\n\
             jwt-secret = \"0123456789abcdef0123456789abcdef\"\n\
             queries-path = \"{queries}\"\n\
             server-reload-token = \"reload-secret\"\n\
             {extra}"
        ),
    )
    .unwrap();
    path
}

/// Reload swaps in new scripts; a failed reload keeps the previous generation.
#[cfg(not(feature = "oracle"))]
#[tokio::test]
async fn reload_swaps_scripts_and_keeps_the_old_generation_on_failure() {
    let dir = queries_dir("reload");
    write_script(&dir, "reports", "active", ACTIVE);
    let config_path = config_file(&dir, "");
    let state = state(Some(config_path.clone()), Recorder::default(), |config| {
        config.queries.path = Some(dir.to_string_lossy().into_owned());
        config.server.reload_token = Some("reload-secret".to_string());
    });

    let (status, body) = get(state.clone(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("/_QUERIES/reports/active"));
    assert!(!body.contains("/_QUERIES/reports/fresh"));

    // The file appears after startup: only a reload publishes it.
    write_script(&dir, "reports", "fresh", ACTIVE);

    // Without the token the endpoint refuses and changes nothing.
    let (status, body) = send(
        state.clone(),
        Request::builder()
            .method("POST")
            .uri("/_reload")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("PGRSTX04"), "body was {body}");

    let (status, body) = send(
        state.clone(),
        Request::builder()
            .method("POST")
            .uri("/_reload")
            .header("x-orest-reload-token", "reload-secret")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body was {body}");
    assert!(body.contains("\"scripts\":2"), "body was {body}");
    assert!(body.contains("\"generation\":2"), "body was {body}");

    let (_, body) = get(state.clone(), "/").await;
    assert!(body.contains("/_QUERIES/reports/fresh"), "body was {body}");

    // A configuration that cannot be parsed must leave the running generation
    // untouched.
    config_file(&dir, "server-port = not-a-number\n");
    let (status, body) = send(
        state.clone(),
        Request::builder()
            .method("POST")
            .uri("/_reload")
            .header("x-orest-reload-token", "reload-secret")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("PGRSTX05"), "body was {body}");

    let (status, body) = get(state, "/").await;
    assert_eq!(status, StatusCode::OK, "body was {body}");
    assert!(body.contains("/_QUERIES/reports/fresh"), "body was {body}");
}
