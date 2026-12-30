//! End-to-end write path, RPC and the JWT-to-session chain, with a stand-in
//! database.
//!
//! These tests assert the statements that would be sent to Oracle (including
//! binds), the session state (role, schema, claims) and the HTTP contract
//! (status codes, `Location`, `Preference-Applied`), which is everything a real
//! database is not needed for.

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use orest::config::{AuthConfig, DbConfig, IdentifierCase, QueriesConfig, ServerConfig};
use orest::db::{Database, DbJob, DbSession, QueryOutcome};
use orest::error::ApiError;
use orest::schema::{
    Column, ColumnType, ParamMode, Relation, RelationKind, Routine, RoutineParam, SchemaCache,
};
use orest::server::{AppState, DbParts, ProcessParts, router};
use orest::sql::{BindValue, SqlQuery};
use serde_json::json;
use tower::ServiceExt;

#[derive(Debug, Clone)]
struct Recorded {
    sql: String,
    binds: Vec<BindValue>,
}

#[derive(Clone, Default)]
struct Recorder {
    queries: Arc<Mutex<Vec<Recorded>>>,
    roles: Arc<Mutex<Vec<Option<String>>>>,
    schemas: Arc<Mutex<Vec<String>>>,
    contexts: Arc<Mutex<Vec<(String, String)>>>,
    commits: Arc<Mutex<u32>>,
    rollbacks: Arc<Mutex<u32>>,
}

struct FakeDatabase {
    recorder: Recorder,
    /// Rows returned by a JSON read.
    rows: Vec<String>,
    /// Rows returned by a `SELECT ROWIDTOCHAR(...)`.
    rowids: Vec<String>,
    affected: u64,
}

struct FakeSession {
    recorder: Recorder,
    rows: Vec<String>,
    rowids: Vec<String>,
    affected: u64,
}

impl DbSession for FakeSession {
    fn fetch(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError> {
        self.recorder.queries.lock().unwrap().push(Recorded {
            sql: query.sql.clone(),
            binds: query.binds.clone(),
        });
        let rows = if query.sql.starts_with("SELECT ROWIDTOCHAR") {
            self.rowids.clone()
        } else {
            self.rows.clone()
        };
        Ok(QueryOutcome {
            rows,
            total: None,
            affected: None,
        })
    }

    fn execute(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError> {
        self.recorder.queries.lock().unwrap().push(Recorded {
            sql: query.sql.clone(),
            binds: query.binds.clone(),
        });
        Ok(QueryOutcome {
            affected: Some(self.affected),
            ..QueryOutcome::default()
        })
    }

    fn begin(&mut self) -> Result<(), ApiError> {
        Ok(())
    }

    fn commit(&mut self) -> Result<(), ApiError> {
        *self.recorder.commits.lock().unwrap() += 1;
        Ok(())
    }

    fn rollback(&mut self) -> Result<(), ApiError> {
        *self.recorder.rollbacks.lock().unwrap() += 1;
        Ok(())
    }

    fn set_role(&mut self, role: Option<&str>) -> Result<(), ApiError> {
        self.recorder
            .roles
            .lock()
            .unwrap()
            .push(role.map(str::to_string));
        Ok(())
    }

    fn set_current_schema(&mut self, schema: &str) -> Result<(), ApiError> {
        self.recorder
            .schemas
            .lock()
            .unwrap()
            .push(schema.to_string());
        Ok(())
    }

    fn set_context(&mut self, key: &str, value: &str) -> Result<(), ApiError> {
        self.recorder
            .contexts
            .lock()
            .unwrap()
            .push((key.to_string(), value.to_string()));
        Ok(())
    }

    fn set_statement_timeout(&mut self, _millis: u64) -> Result<(), ApiError> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl Database for FakeDatabase {
    async fn run(&self, job: DbJob) -> Result<QueryOutcome, ApiError> {
        let mut session = FakeSession {
            recorder: self.recorder.clone(),
            rows: self.rows.clone(),
            rowids: self.rowids.clone(),
            affected: self.affected,
        };
        let result = job(&mut session);
        if result.is_err() {
            // Mirrors `OracleDatabase::with_session`, which rolls back a failed
            // unit of work before the connection goes back to the pool.
            let _ = session.rollback();
        }
        result
    }
}

fn column(name: &str, data_type: ColumnType, type_name: &str) -> Column {
    Column {
        name: name.to_string(),
        data_type,
        type_name: type_name.to_string(),
        nullable: true,
        position: 1,
        virtual_column: false,
    }
}

fn todos() -> Relation {
    Relation {
        schema: "API".to_string(),
        name: "TODOS".to_string(),
        kind: RelationKind::Table,
        columns: vec![
            column("ID", ColumnType::Integer, "NUMBER"),
            column("TITLE", ColumnType::Text, "VARCHAR2"),
        ],
        primary_key: vec!["ID".to_string()],
    }
}

fn cache() -> SchemaCache {
    let mut schema = SchemaCache::new(vec!["API".to_string()], IdentifierCase::Preserve);
    schema.insert_relation(todos());
    schema.insert_routine(Routine {
        schema: "API".to_string(),
        package: None,
        name: "ADD_ONE".to_string(),
        params: vec![RoutineParam {
            name: "P_VALUE".to_string(),
            type_name: "NUMBER".to_string(),
            mode: ParamMode::In,
            position: 1,
        }],
        return_type: Some("NUMBER".to_string()),
        is_procedure: false,
    });
    schema.insert_routine(Routine {
        schema: "API".to_string(),
        package: None,
        name: "NOTE".to_string(),
        params: vec![RoutineParam {
            name: "P_TEXT".to_string(),
            type_name: "VARCHAR2".to_string(),
            mode: ParamMode::In,
            position: 1,
        }],
        return_type: None,
        is_procedure: true,
    });
    schema
}

fn state(database: FakeDatabase) -> Arc<AppState> {
    state_with(
        database,
        DbConfig {
            schemas: vec!["API".to_string()],
            anon_role: Some("anon".to_string()),
            jwt_context: true,
            ..Default::default()
        },
    )
}

fn state_with(database: FakeDatabase, db_config: DbConfig) -> Arc<AppState> {
    AppState::new(ProcessParts {
        server: ServerConfig::default(),
        auth: AuthConfig {
            jwt_secret: Some("secret".to_string()),
            ..Default::default()
        },
        queries: QueriesConfig::default(),
        config_path: None,
        databases: vec![DbParts {
            name: "main".to_string(),
            db: db_config,
            schema: cache(),
            database: Arc::new(database),
            schema_loaded: true,
        }],
    })
}

fn database(recorder: &Recorder) -> FakeDatabase {
    FakeDatabase {
        recorder: recorder.clone(),
        rows: vec![r#"{"ID":1,"TITLE":"a"}"#.to_string()],
        rowids: vec!["AAA".to_string()],
        affected: 1,
    }
}

async fn send(
    state: Arc<AppState>,
    method: &str,
    uri: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder
        .body(
            body.map(|body| Body::from(body.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .unwrap();
    let response = router(state).oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn mutations_always_report_a_content_range() {
    // `POST`/`DELETE` never leave a range: `*` on the left of the slash.
    let recorder = Recorder::default();
    let (_, headers, _) = send(
        state(database(&recorder)),
        "POST",
        "/main/todos",
        Some(r#"{"id":1}"#),
        &[("prefer", "return=minimal")],
    )
    .await;
    assert_eq!(headers.get("content-range").unwrap(), "*/*");

    let recorder = Recorder::default();
    let (_, headers, _) = send(
        state(database(&recorder)),
        "POST",
        "/main/todos",
        Some(r#"{"id":1}"#),
        &[("prefer", "return=minimal"), ("prefer", "count=exact")],
    )
    .await;
    assert_eq!(headers.get("content-range").unwrap(), "*/1");

    let recorder = Recorder::default();
    let (_, headers, _) = send(
        state(database(&recorder)),
        "DELETE",
        "/main/todos?id=eq.1",
        None,
        &[("prefer", "return=minimal"), ("prefer", "count=exact")],
    )
    .await;
    assert_eq!(headers.get("content-range").unwrap(), "*/1");

    // `PATCH` reports the range of the rows it changed.
    let recorder = Recorder::default();
    let (_, headers, _) = send(
        state(database(&recorder)),
        "PATCH",
        "/main/todos?id=eq.1",
        Some(r#"{"title":"b"}"#),
        &[("prefer", "return=minimal")],
    )
    .await;
    assert_eq!(headers.get("content-range").unwrap(), "0-0/*");
}

#[tokio::test]
async fn disabled_methods_answer_405_without_touching_the_database() {
    let recorder = Recorder::default();
    let state = state_with(
        database(&recorder),
        DbConfig {
            schemas: vec!["API".to_string()],
            anon_role: Some("anon".to_string()),
            disabled_methods: vec!["DELETE".to_string()],
            ..Default::default()
        },
    );

    let (status, _, body) = send(
        state.clone(),
        "DELETE",
        "/main/todos?id=eq.1",
        None,
        &[("prefer", "return=minimal")],
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(body.contains("PGRST117"), "{body}");
    assert!(
        recorder.queries.lock().unwrap().is_empty(),
        "the disabled method must not reach the session"
    );
    assert!(recorder.roles.lock().unwrap().is_empty());

    // The other methods keep working. `OPTIONS` is answered by the CORS layer
    // before the router (tower-http treats every OPTIONS as a preflight), so
    // the real method gate is the 405 above.
    let (status, _, _) = send(
        state.clone(),
        "PATCH",
        "/main/todos?id=eq.1",
        Some(r#"{"title":"b"}"#),
        &[("prefer", "return=minimal")],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // The OpenAPI document no longer advertises the disabled operation.
    let (_, _, body) = send(state, "GET", "/main", None, &[]).await;
    let document: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(document["paths"]["/TODOS"]["delete"].is_null());
    assert!(document["paths"]["/TODOS"]["patch"].is_object());
}

#[tokio::test]
async fn pre_request_runs_before_the_main_statement() {
    let recorder = Recorder::default();
    let state = state_with(
        database(&recorder),
        DbConfig {
            schemas: vec!["API".to_string()],
            anon_role: Some("anon".to_string()),
            pre_request: Some("API.PRE_REQUEST".to_string()),
            ..Default::default()
        },
    );

    let (status, _, _) = send(state, "GET", "/main/todos", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    let queries = recorder.queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 2, "{queries:?}");
    assert_eq!(
        queries[0].sql, "BEGIN \"API\".\"PRE_REQUEST\"; END;",
        "pre-request must run first"
    );
    assert!(queries[1].sql.starts_with("SELECT JSON_OBJECT("));
}

#[tokio::test]
async fn a_trailing_slash_on_the_database_is_not_a_write_endpoint() {
    let recorder = Recorder::default();
    // `POST /main/` must never fall through to the OpenAPI handler as a write.
    let (status, _, body) = send(
        state(database(&recorder)),
        "POST",
        "/main/",
        Some("{}"),
        &[],
    )
    .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert!(
        status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED,
        "{status} {body}"
    );
    assert!(recorder.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disabling_get_also_blocks_head_and_the_document() {
    let recorder = Recorder::default();
    let state = state_with(
        database(&recorder),
        DbConfig {
            schemas: vec!["API".to_string()],
            anon_role: Some("anon".to_string()),
            disabled_methods: vec!["GET".to_string()],
            ..Default::default()
        },
    );

    for (method, uri, body) in [
        ("GET", "/main/todos", None),
        ("HEAD", "/main/todos", None),
        // The gate sits before dispatch, so the OpenAPI document and `/rpc`
        // are refused through the same setting.
        ("GET", "/main", None),
        ("GET", "/main/rpc/add_one?p_value=1", None),
    ] {
        let (status, _, _) = send(state.clone(), method, uri, body, &[]).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
    }
    assert!(recorder.queries.lock().unwrap().is_empty());

    // POST is not disabled and still runs.
    let (status, _, _) = send(
        state,
        "POST",
        "/main/todos",
        Some(r#"{"id":1}"#),
        &[("prefer", "return=minimal")],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn post_returns_the_created_rows_and_a_location() {
    let recorder = Recorder::default();
    let (status, headers, body) = send(
        state(database(&recorder)),
        "POST",
        "/main/todos",
        Some(r#"{"id":1,"title":"a"}"#),
        &[("prefer", "return=representation")],
    )
    .await;

    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        headers.get(header::LOCATION).unwrap(),
        "/main/todos?id=eq.1"
    );
    assert_eq!(body, r#"[{"ID":1,"TITLE":"a"}]"#);
    assert_eq!(
        headers.get("preference-applied").unwrap(),
        "return=representation"
    );

    let queries = recorder.queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 2, "{queries:?}");
    assert_eq!(
        queries[0].sql,
        "INSERT INTO \"API\".\"TODOS\" (\"ID\", \"TITLE\") VALUES (:1, :2)"
    );
    assert_eq!(
        queries[0].binds,
        vec![
            BindValue::Number("1".to_string()),
            BindValue::Text("a".to_string())
        ]
    );
    assert!(
        queries[1].sql.contains("WHERE t.\"ID\" IN (:1)"),
        "{:?}",
        queries[1]
    );
    assert_eq!(*recorder.commits.lock().unwrap(), 1);
}

#[tokio::test]
async fn post_of_several_rows_uses_insert_all() {
    let recorder = Recorder::default();
    let (status, headers, _) = send(
        state(database(&recorder)),
        "POST",
        "/main/todos",
        Some(r#"[{"id":1},{"id":2}]"#),
        &[("prefer", "return=minimal")],
    )
    .await;

    assert_eq!(status, StatusCode::CREATED);
    // The location comes from the first row that carried a primary key.
    assert_eq!(
        headers.get(header::LOCATION).unwrap(),
        "/main/todos?id=eq.1"
    );
    let queries = recorder.queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 1);
    assert!(
        queries[0].sql.starts_with("INSERT ALL"),
        "{}",
        queries[0].sql
    );
    assert!(queries[0].sql.ends_with("SELECT 1 FROM DUAL"));
}

#[tokio::test]
async fn post_of_an_empty_object_inserts_the_column_defaults() {
    let recorder = Recorder::default();
    let (status, _, _) = send(
        state(database(&recorder)),
        "POST",
        "/main/todos",
        Some("{}"),
        &[("prefer", "return=minimal")],
    )
    .await;

    assert_eq!(status, StatusCode::CREATED);
    let queries = recorder.queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 1, "{queries:?}");
    // Oracle has no `INSERT INTO t DEFAULT VALUES`; listing the columns with the
    // `DEFAULT` keyword is the way to let the database apply the defaults.
    assert_eq!(
        queries[0].sql,
        "INSERT INTO \"API\".\"TODOS\" (\"ID\", \"TITLE\") VALUES (DEFAULT, DEFAULT)"
    );
    assert!(queries[0].binds.is_empty(), "{:?}", queries[0].binds);
}

#[tokio::test]
async fn upsert_rejects_rows_with_different_columns_under_missing_default() {
    let recorder = Recorder::default();
    let (status, _, body) = send(
        state(database(&recorder)),
        "POST",
        "/main/todos",
        Some(r#"[{"id":1,"title":"a"},{"id":2}]"#),
        &[("prefer", "resolution=merge-duplicates")],
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("PGRST102"), "{body}");
    assert!(recorder.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn upsert_uses_merge() {
    let recorder = Recorder::default();
    let (status, _, _) = send(
        state(database(&recorder)),
        "POST",
        "/main/todos",
        Some(r#"{"id":1,"title":"a"}"#),
        &[("prefer", "resolution=merge-duplicates")],
    )
    .await;

    assert_eq!(status, StatusCode::CREATED);
    let queries = recorder.queries.lock().unwrap().clone();
    assert!(
        queries[0].sql.starts_with("MERGE INTO \"API\".\"TODOS\""),
        "{}",
        queries[0].sql
    );
    assert!(queries[0].sql.contains("WHEN MATCHED THEN UPDATE SET"));
}

#[tokio::test]
async fn patch_targets_rowids_and_returns_the_updated_rows() {
    let recorder = Recorder::default();
    let (status, headers, body) = send(
        state(database(&recorder)),
        "PATCH",
        "/main/todos?id=eq.1",
        Some(r#"{"title":"b"}"#),
        &[("prefer", "return=representation")],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"[{"ID":1,"TITLE":"a"}]"#);
    assert!(headers.get(header::LOCATION).is_none());

    let queries = recorder.queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 3, "{queries:?}");
    assert!(
        queries[0].sql.starts_with("SELECT ROWIDTOCHAR(t.ROWID)"),
        "{}",
        queries[0].sql
    );
    assert_eq!(
        queries[1].sql,
        "UPDATE \"API\".\"TODOS\" SET \"TITLE\" = :1 WHERE ROWID IN (:2)"
    );
    assert_eq!(
        queries[2].sql,
        "SELECT JSON_OBJECT('ID' VALUE t.\"ID\", 'TITLE' VALUE t.\"TITLE\" RETURNING CLOB) AS \"pgrst_json\" FROM \"API\".\"TODOS\" t WHERE t.ROWID IN (:1)"
    );
}

#[tokio::test]
async fn delete_with_minimal_representation_answers_204() {
    let recorder = Recorder::default();
    let (status, _, body) = send(
        state(database(&recorder)),
        "DELETE",
        "/main/todos?id=eq.1",
        None,
        &[],
    )
    .await;

    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    let queries = recorder.queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 2, "{queries:?}");
    assert!(
        queries[1]
            .sql
            .starts_with("DELETE FROM \"API\".\"TODOS\" WHERE ROWID IN")
    );
}

#[tokio::test]
async fn delete_with_representation_reads_the_rows_first() {
    let recorder = Recorder::default();
    let (status, _, body) = send(
        state(database(&recorder)),
        "DELETE",
        "/main/todos?id=eq.1",
        None,
        &[("prefer", "return=representation")],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"[{"ID":1,"TITLE":"a"}]"#);
    let queries = recorder.queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 3, "{queries:?}");
    assert!(
        queries[1].sql.contains("SELECT JSON_OBJECT"),
        "{}",
        queries[1].sql
    );
    assert!(queries[2].sql.starts_with("DELETE FROM"));
}

#[tokio::test]
async fn max_affected_is_enforced_before_the_commit() {
    let recorder = Recorder::default();
    let (status, _, body) = send(
        state(database(&recorder)),
        "PATCH",
        "/main/todos",
        Some(r#"{"title":"b"}"#),
        &[("prefer", "handling=strict, max-affected=0")],
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("PGRST124"), "{body}");
    assert_eq!(*recorder.rollbacks.lock().unwrap(), 1);
    assert_eq!(*recorder.commits.lock().unwrap(), 0);
}

#[tokio::test]
async fn tx_rollback_rolls_the_transaction_back() {
    let recorder = Recorder::default();
    let (status, _, _) = send(
        state(database(&recorder)),
        "POST",
        "/main/todos",
        Some(r#"{"id":1}"#),
        &[("prefer", "tx=rollback")],
    )
    .await;

    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(*recorder.rollbacks.lock().unwrap(), 1);
    assert_eq!(*recorder.commits.lock().unwrap(), 0);
}

#[tokio::test]
async fn jwt_role_and_claims_reach_the_session() {
    let recorder = Recorder::default();
    let token = encode(
        &Header::new(Algorithm::HS256),
        &json!({"role": "admin", "sub": "42"}),
        &EncodingKey::from_secret(b"secret").unwrap(),
    )
    .unwrap();

    let (status, _, _) = send(
        state(database(&recorder)),
        "POST",
        "/main/todos",
        Some(r#"{"id":1}"#),
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await;

    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        recorder.roles.lock().unwrap().last().unwrap().as_deref(),
        Some("admin")
    );
    assert_eq!(
        recorder.schemas.lock().unwrap().last().unwrap(),
        "API",
        "the current schema is switched on the session"
    );
    let contexts = recorder.contexts.lock().unwrap().clone();
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].0, "request.jwt.claims");
    assert!(
        contexts[0].1.contains("\"role\":\"admin\""),
        "{}",
        contexts[0].1
    );
    assert!(
        contexts[0].1.contains("\"sub\":\"42\""),
        "{}",
        contexts[0].1
    );
}

#[tokio::test]
async fn rpc_calls_functions_and_unwraps_the_result() {
    let recorder = Recorder::default();
    let mut database = database(&recorder);
    database.rows = vec![r#"{"v":2}"#.to_string()];

    let (status, headers, body) = send(
        state(database),
        "GET",
        "/main/rpc/add_one?p_value=1",
        None,
        &[],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json; charset=utf-8"
    );
    assert_eq!(body, "2");

    let queries = recorder.queries.lock().unwrap().clone();
    assert_eq!(
        queries[0].sql,
        "SELECT JSON_OBJECT('v' VALUE \"API\".\"ADD_ONE\"(:1) RETURNING CLOB) AS \"pgrst_json\" FROM DUAL"
    );
    assert_eq!(queries[0].binds, vec![BindValue::Text("1".to_string())]);
}

#[tokio::test]
async fn rpc_calls_procedures_with_a_json_body() {
    let recorder = Recorder::default();
    let (status, _, body) = send(
        state(database(&recorder)),
        "POST",
        "/main/rpc/note",
        Some(r#"{"p_text":"hello"}"#),
        &[],
    )
    .await;

    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    let queries = recorder.queries.lock().unwrap().clone();
    assert_eq!(queries[0].sql, "BEGIN \"API\".\"NOTE\"(:1); END;");
    assert_eq!(queries[0].binds, vec![BindValue::Text("hello".to_string())]);
}

#[tokio::test]
async fn unknown_routines_are_reported() {
    let recorder = Recorder::default();
    let (status, _, body) = send(
        state(database(&recorder)),
        "GET",
        "/main/rpc/missing",
        None,
        &[],
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("PGRST202"), "{body}");
}

#[tokio::test]
async fn unsupported_methods_are_reported() {
    let recorder = Recorder::default();
    let (status, _, body) = send(
        state(database(&recorder)),
        "PUT",
        "/main/todos",
        Some(r#"{"id":1}"#),
        &[],
    )
    .await;

    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(body.contains("PGRST117"), "{body}");
}
