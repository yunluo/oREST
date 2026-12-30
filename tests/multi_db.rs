//! End-to-end tests for named databases (`[db.<name>]` sections): everything
//! under `/{name}/...` is served by that database's own generation, while the
//! unprefixed routes keep serving the default database.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use orest::config::{AuthConfig, DbConfig, IdentifierCase, QueriesConfig, ServerConfig};
use orest::db::{Database, DbJob, DbSession, QueryOutcome};
use orest::error::ApiError;
use orest::schema::{Column, ColumnType, Relation, RelationKind, SchemaCache};
use orest::server::{AppState, DbParts, ProcessParts, router};
use orest::sql::SqlQuery;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Recorder {
    calls: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
    fn queries(&self) -> Vec<String> {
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

impl FakeSession {
    fn record(&self, query: &SqlQuery) {
        self.recorder.calls.lock().unwrap().push(query.sql.clone());
    }
}

impl DbSession for FakeSession {
    fn fetch(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError> {
        self.record(query);
        Ok(QueryOutcome {
            rows: self.rows.clone(),
            total: None,
            affected: None,
        })
    }

    fn execute(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError> {
        self.record(query);
        Ok(QueryOutcome {
            affected: Some(1),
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

    fn set_role(&mut self, _: Option<&str>) -> Result<(), ApiError> {
        Ok(())
    }

    fn set_current_schema(&mut self, _: &str) -> Result<(), ApiError> {
        Ok(())
    }

    fn set_context(&mut self, _: &str, _: &str) -> Result<(), ApiError> {
        Ok(())
    }

    fn set_statement_timeout(&mut self, _: u64) -> Result<(), ApiError> {
        Ok(())
    }
}

/// Both databases expose the same `TODOS` table in their own schema, so a
/// prefixed request can only be told apart by which fake database answered.
fn cache(schema_name: &str) -> SchemaCache {
    let mut schema = SchemaCache::new(vec![schema_name.to_string()], IdentifierCase::Preserve);
    schema.insert_relation(Relation {
        schema: schema_name.to_string(),
        name: "TODOS".to_string(),
        kind: RelationKind::Table,
        columns: vec![
            Column {
                name: "ID".to_string(),
                data_type: ColumnType::Integer,
                type_name: "NUMBER".to_string(),
                nullable: false,
                position: 1,
                virtual_column: false,
            },
            Column {
                name: "TITLE".to_string(),
                data_type: ColumnType::Text,
                type_name: "VARCHAR2".to_string(),
                nullable: true,
                position: 2,
                virtual_column: false,
            },
        ],
        primary_key: vec!["ID".to_string()],
    });
    schema
}

fn database(recorder: &Recorder, marker: &str) -> FakeDatabase {
    FakeDatabase {
        recorder: recorder.clone(),
        rows: vec![format!(r#"{{"SOURCE":"{marker}"}}"#)],
    }
}

/// Two databases, `main` (rows say `main`) and `legacy` (rows say `legacy`),
/// both exposing the same `TODOS` table.
fn two_db_state(
    config_path: Option<PathBuf>,
    main_db: FakeDatabase,
    legacy_db: FakeDatabase,
    configure: impl FnOnce(&mut ServerConfig),
) -> Arc<AppState> {
    let mut server = ServerConfig::default();
    configure(&mut server);

    let anon = || Some("anon".to_string());
    AppState::new(ProcessParts {
        server,
        auth: AuthConfig {
            jwt_secret: Some("0123456789abcdef0123456789abcdef".to_string()),
            ..Default::default()
        },
        queries: QueriesConfig::default(),
        config_path,
        databases: vec![
            DbParts {
                name: "main".to_string(),
                db: DbConfig {
                    schemas: vec!["API".to_string()],
                    anon_role: anon(),
                    ..Default::default()
                },
                schema: cache("API"),
                database: Arc::new(main_db),
                schema_loaded: true,
            },
            DbParts {
                name: "legacy".to_string(),
                db: DbConfig {
                    schemas: vec!["MES".to_string()],
                    anon_role: anon(),
                    ..Default::default()
                },
                schema: cache("MES"),
                database: Arc::new(legacy_db),
                schema_loaded: true,
            },
        ],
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

#[tokio::test]
async fn prefixes_route_to_their_own_database() {
    let main_recorder = Recorder::default();
    let legacy_recorder = Recorder::default();
    let state = two_db_state(
        None,
        database(&main_recorder, "main"),
        database(&legacy_recorder, "legacy"),
        |_| {},
    );

    // Each prefix serves its own database.
    let (status, body) = get(state.clone(), "/main/todos").await;
    assert_eq!(status, StatusCode::OK, "body was {body}");
    assert!(body.contains("main"), "body was {body}");
    assert!(legacy_recorder.queries().is_empty());

    let (status, body) = get(state.clone(), "/legacy/todos").await;
    assert_eq!(status, StatusCode::OK, "body was {body}");
    assert!(body.contains("legacy"), "body was {body}");
    assert!(!legacy_recorder.queries().is_empty());
    assert_eq!(
        main_recorder.queries().len(),
        1,
        "the other database must not be queried"
    );

    // Prefix matching is case-insensitive, like every other URL segment.
    let (status, body) = get(state, "/LEGACY/todos").await;
    assert_eq!(status, StatusCode::OK, "body was {body}");
    assert!(body.contains("legacy"), "body was {body}");
}

#[tokio::test]
async fn unknown_databases_and_deeper_paths_are_404() {
    let state = two_db_state(
        None,
        database(&Recorder::default(), "main"),
        database(&Recorder::default(), "legacy"),
        |_| {},
    );

    let (status, _) = get(state.clone(), "/nope/todos").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // An unknown table under a known database is a plain 404 as well.
    let (status, _) = get(state.clone(), "/legacy/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Three segments have no meaning under a database prefix.
    let (status, _) = get(state.clone(), "/legacy/todos/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A missing script under an existing location is the script 404.
    let (status, _) = get(state.clone(), "/legacy/_QUERIES/reports/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn writes_run_on_the_named_database() {
    let main_recorder = Recorder::default();
    let legacy_recorder = Recorder::default();
    let state = two_db_state(
        None,
        database(&main_recorder, "main"),
        database(&legacy_recorder, "legacy"),
        |_| {},
    );

    let (status, _) = send(
        state,
        Request::builder()
            .method("POST")
            .uri("/legacy/todos")
            .body(Body::from(r#"{"ID":1,"TITLE":"x"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(!legacy_recorder.queries().is_empty());
    assert!(main_recorder.queries().is_empty());
}

/// Reload rebuilds real pools, so it can only run offline: without the
/// `oracle` feature `build_generation` never touches a database, which keeps
/// the registry lifecycle (new database published, dropped one removed)
/// testable without an Oracle server.
#[cfg(not(feature = "oracle"))]
#[tokio::test]
async fn reload_publishes_new_and_removes_dropped_databases() {
    let dir = std::env::temp_dir().join(format!(
        "orest-multi-db-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("orest.toml");
    std::fs::write(
        &config_path,
        "[db.main]\n\
         uri = \"oracle://api:secret@localhost:1521/orclpdb\"\n\
         schemas = [\"API\"]\n\
         anon-role = \"anon\"\n\
         [db.legacy]\n\
         uri = \"oracle://scott:tiger@oldhost:1521/LEGACY\"\n\
         schemas = [\"MES\"]\n\
         [server]\n\
         reload-token = \"reload-secret\"\n",
    )
    .unwrap();

    let state = two_db_state(
        Some(config_path.clone()),
        database(&Recorder::default(), "main"),
        database(&Recorder::default(), "legacy"),
        |server| server.reload_token = Some("reload-secret".to_string()),
    );

    let (status, body) = get(state.clone(), "/legacy/todos").await;
    assert_eq!(status, StatusCode::OK, "body was {body}");

    // The configuration swaps `legacy` for `fresh`.
    std::fs::write(
        &config_path,
        "[db.main]\n\
         uri = \"oracle://api:secret@localhost:1521/orclpdb\"\n\
         schemas = [\"API\"]\n\
         anon-role = \"anon\"\n\
         [db.fresh]\n\
         uri = \"oracle://new:pw@newhost:1521/FRESH\"\n\
         schemas = [\"FRESH\"]\n\
         anon-role = \"anon\"\n\
         [server]\n\
         reload-token = \"reload-secret\"\n",
    )
    .unwrap();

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
    assert!(body.contains("\"failed\":[]"), "body was {body}");
    assert!(body.contains("\"name\":\"fresh\""), "body was {body}");
    assert!(!body.contains("\"name\":\"legacy\""), "body was {body}");

    // The dropped database stops being served; the new one is published (its
    // offline cache is empty, so the table itself is a plain 404).
    let (status, _) = get(state.clone(), "/legacy/todos").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(state, "/fresh/todos").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(&dir);
}
