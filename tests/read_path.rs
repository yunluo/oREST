//! End-to-end GET path with a stand-in database.
//!
//! These tests prove the wiring that cannot be exercised without an Oracle
//! server: routing, schema cache lookup, `ReadPlan` building, SQL generation
//! (including the binds that would be sent to Oracle) and response rendering.
//! `tests/oracle_schema.rs` covers the data dictionary side; the actual driver
//! behaviour is checked by `cargo run --features oracle --bin spike` against a
//! real database.

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use orest::config::{AuthConfig, DbConfig, IdentifierCase, QueriesConfig, ServerConfig};
use orest::db::{Database, DbJob, DbSession, QueryOutcome};
use orest::error::ApiError;
use orest::schema::{
    Cardinality, Column, ColumnType, Relation, RelationKind, Relationship, SchemaCache,
};
use orest::server::{AppState, DbParts, ProcessParts, router};
use orest::sql::{BindValue, SqlQuery};
use tower::ServiceExt;

#[derive(Debug, Clone)]
struct Recorded {
    sql: String,
    binds: Vec<BindValue>,
}

#[derive(Clone, Default)]
struct Recorder {
    calls: Arc<Mutex<Vec<Recorded>>>,
}

impl Recorder {
    fn queries(&self) -> Vec<Recorded> {
        self.calls.lock().unwrap().clone()
    }
}

struct FakeDatabase {
    recorder: Recorder,
    rows: Vec<String>,
    total: Option<i64>,
}

struct FakeSession {
    recorder: Recorder,
    rows: Vec<String>,
    total: Option<i64>,
}

impl DbSession for FakeSession {
    fn fetch(&mut self, query: &SqlQuery) -> Result<QueryOutcome, ApiError> {
        self.recorder.calls.lock().unwrap().push(Recorded {
            sql: query.sql.clone(),
            binds: query.binds.clone(),
        });
        Ok(QueryOutcome {
            rows: self.rows.clone(),
            total: self.total,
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

#[async_trait::async_trait]
impl Database for FakeDatabase {
    async fn run(&self, job: DbJob) -> Result<QueryOutcome, ApiError> {
        let mut session = FakeSession {
            recorder: self.recorder.clone(),
            rows: self.rows.clone(),
            total: self.total,
        };
        job(&mut session)
    }
}

fn todos() -> Relation {
    Relation {
        schema: "API".to_string(),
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
    }
}

fn projects() -> Relation {
    Relation {
        schema: "API".to_string(),
        name: "PROJECTS".to_string(),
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
                name: "NAME".to_string(),
                data_type: ColumnType::Text,
                type_name: "VARCHAR2".to_string(),
                nullable: true,
                position: 2,
                virtual_column: false,
            },
        ],
        primary_key: vec!["ID".to_string()],
    }
}

fn state(loaded: bool, database: FakeDatabase) -> Arc<AppState> {
    state_configured(loaded, database, |db| {
        db.anon_role = Some("anon".to_string());
    })
}

/// The same state with the database part configurable, which the root
/// endpoint and row-limit tests need.
fn state_configured(
    loaded: bool,
    database: FakeDatabase,
    configure: impl FnOnce(&mut DbConfig),
) -> Arc<AppState> {
    state_configured_full(loaded, database, configure, |_| {})
}

/// The same state with the database and the auth group configurable, which
/// the query-token tests need.
fn state_configured_full(
    loaded: bool,
    database: FakeDatabase,
    configure_db: impl FnOnce(&mut DbConfig),
    configure_auth: impl FnOnce(&mut AuthConfig),
) -> Arc<AppState> {
    let mut db_config = DbConfig {
        schemas: vec!["API".to_string()],
        ..Default::default()
    };
    configure_db(&mut db_config);
    let mut schema = SchemaCache::new(db_config.schemas.clone(), IdentifierCase::Preserve);
    let mut todos = todos();
    todos.columns.push(Column {
        name: "PROJECT_ID".to_string(),
        data_type: ColumnType::Integer,
        type_name: "NUMBER".to_string(),
        nullable: true,
        position: 3,
        virtual_column: false,
    });
    schema.insert_relation(todos);
    schema.insert_relation(projects());
    schema.insert_relationship(Relationship {
        constraint_name: "FK_TODOS_PROJECT".to_string(),
        source_schema: "API".to_string(),
        source_table: "TODOS".to_string(),
        source_columns: vec!["PROJECT_ID".to_string()],
        target_schema: "API".to_string(),
        target_table: "PROJECTS".to_string(),
        target_columns: vec!["ID".to_string()],
        cardinality: Cardinality::ManyToOne,
    });
    schema.insert_relationship(Relationship {
        constraint_name: "FK_TODOS_PROJECT".to_string(),
        source_schema: "API".to_string(),
        source_table: "PROJECTS".to_string(),
        target_columns: vec!["ID".to_string()],
        source_columns: vec!["PROJECT_ID".to_string()],
        target_table: "TODOS".to_string(),
        target_schema: "API".to_string(),
        cardinality: Cardinality::OneToMany,
    });
    AppState::new(ProcessParts {
        server: ServerConfig::default(),
        auth: {
            let mut auth = AuthConfig {
                jwt_secret: Some("secret".to_string()),
                ..Default::default()
            };
            configure_auth(&mut auth);
            auth
        },
        queries: QueriesConfig::default(),
        config_path: None,
        databases: vec![DbParts {
            name: "main".to_string(),
            db: db_config,
            schema,
            database: Arc::new(database),
            schema_loaded: loaded,
        }],
    })
}

async fn get(state: Arc<AppState>, uri: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .uri(uri)
        .header("prefer", "count=exact")
        .body(Body::empty())
        .unwrap();
    let response = router(state).oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn get_table_runs_the_planned_sql_and_renders_rows() {
    let recorder = Recorder::default();
    let database = FakeDatabase {
        recorder: recorder.clone(),
        rows: vec![
            r#"{"ID":2,"TITLE":"second"}"#.to_string(),
            r#"{"ID":1,"TITLE":"first"}"#.to_string(),
        ],
        total: Some(5),
    };

    let (status, body) = get(
        state(true, database),
        "/main/todos?select=id,title&id=gt.0&order=id.desc&limit=2",
    )
    .await;

    // Two rows out of a known total of five is a partial response.
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        body,
        r#"[{"ID":2,"TITLE":"second"},{"ID":1,"TITLE":"first"}]"#
    );

    let queries = recorder.queries();
    assert_eq!(queries.len(), 1, "one statement per GET");
    let sql = &queries[0].sql;
    assert!(sql.starts_with("SELECT JSON_OBJECT("), "{sql}");
    assert!(sql.contains(r#"'ID' VALUE t."ID""#), "{sql}");
    assert!(sql.contains(r#"FROM "API"."TODOS" t"#), "{sql}");
    assert!(sql.contains(r#"WHERE t."ID" > :1"#), "{sql}");
    assert!(sql.contains(r#"ORDER BY t."ID" DESC"#), "{sql}");
    assert!(
        sql.ends_with("OFFSET 0 ROWS FETCH NEXT 2 ROWS ONLY"),
        "{sql}"
    );
    assert_eq!(queries[0].binds, vec![BindValue::Text("0".to_string())]);
}

#[tokio::test]
async fn neq_filters_compile_to_an_inequality() {
    let recorder = Recorder::default();
    let database = FakeDatabase {
        recorder: recorder.clone(),
        rows: Vec::new(),
        total: None,
    };

    let (status, body) = get(state(true, database), "/main/todos?id=neq.1").await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let queries = recorder.queries();
    let sql = &queries[0].sql;
    assert!(sql.contains(r#"WHERE t."ID" <> :1"#), "{sql}");
    assert_eq!(queries[0].binds, vec![BindValue::Text("1".to_string())]);
}

#[tokio::test]
async fn long_in_lists_are_split_below_the_oracle_limit() {
    let recorder = Recorder::default();
    let database = FakeDatabase {
        recorder: recorder.clone(),
        rows: Vec::new(),
        total: None,
    };
    let ids: Vec<String> = (0..2500).map(|index| index.to_string()).collect();

    let (status, body) = get(
        state(true, database),
        &format!("/main/todos?id=in.({})", ids.join(",")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let queries = recorder.queries();
    // More than 1000 expressions in one `IN` list raise ORA-01795.
    assert_eq!(queries[0].sql.matches(r#"t."ID" IN ("#).count(), 3);
    assert_eq!(queries[0].binds.len(), 2500);
}

#[tokio::test]
async fn count_is_reported_in_content_range() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: vec![r#"{"ID":1,"TITLE":"first"}"#.to_string()],
        total: Some(5),
    };
    let request = Request::builder()
        .uri("/main/todos?select=id")
        .header("prefer", "count=exact")
        .body(Body::empty())
        .unwrap();
    let response = router(state(true, database))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.headers().get("content-range").unwrap(), "0-0/5");
}

#[tokio::test]
async fn reads_always_report_a_content_range() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: vec![r#"{"ID":1,"TITLE":"first"}"#.to_string()],
        total: None,
    };
    let request = Request::builder()
        .uri("/main/todos?select=id")
        .body(Body::empty())
        .unwrap();
    let response = router(state(true, database))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Without `Prefer: count` the total is unknown, but the range is not.
    assert_eq!(response.headers().get("content-range").unwrap(), "0-0/*");
}

#[tokio::test]
async fn an_offset_past_the_end_is_a_416() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: Vec::new(),
        total: Some(3),
    };
    let request = Request::builder()
        .uri("/main/todos?select=id&offset=4&limit=2")
        .header("prefer", "count=exact")
        .body(Body::empty())
        .unwrap();
    let response = router(state(true, database))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("PGRST103"), "{body}");
}

#[tokio::test]
async fn an_offset_at_the_end_is_an_empty_page() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: Vec::new(),
        total: Some(3),
    };
    let request = Request::builder()
        .uri("/main/todos?select=id&offset=3&limit=2")
        .header("prefer", "count=exact")
        .body(Body::empty())
        .unwrap();
    let response = router(state(true, database))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers().get("content-range").unwrap(), "*/3");
}

#[tokio::test]
async fn the_nulls_stripped_media_type_reaches_the_query() {
    let recorder = Recorder::default();
    let database = FakeDatabase {
        recorder: recorder.clone(),
        rows: vec![r#"{"ID":1}"#.to_string()],
        total: None,
    };
    let request = Request::builder()
        .uri("/main/todos?select=id")
        .header("accept", "application/vnd.pgrst.object+json;nulls=stripped")
        .body(Body::empty())
        .unwrap();
    let response = router(state(true, database))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let queries = recorder.queries();
    assert!(
        queries[0].sql.contains("ABSENT ON NULL RETURNING CLOB"),
        "{}",
        queries[0].sql
    );
}

#[tokio::test]
async fn db_max_rows_caps_the_page() {
    let recorder = Recorder::default();
    let database = FakeDatabase {
        recorder: recorder.clone(),
        rows: Vec::new(),
        total: None,
    };
    let state = state_configured(true, database, |db| {
        db.anon_role = Some("anon".to_string());
        db.max_rows = Some(3);
    });
    let (status, _) = get(state, "/main/todos?select=id").await;

    assert_eq!(status, StatusCode::OK);
    let queries = recorder.queries();
    assert!(
        queries[0].sql.ends_with("FETCH NEXT 3 ROWS ONLY"),
        "{}",
        queries[0].sql
    );
}

#[tokio::test]
async fn unknown_resources_are_reported_from_the_cache() {
    let empty = || FakeDatabase {
        recorder: Recorder::default(),
        rows: Vec::new(),
        total: None,
    };
    // An unknown table under a known database is a cache miss (PGRST205).
    let (status, body) = get(state(true, empty()), "/main/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("PGRST205"), "{body}");

    // A single segment is a database name; an unknown one is a plain 404.
    let (status, body) = get(state(true, empty()), "/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("PGRST125"), "{body}");
}

#[tokio::test]
async fn requests_are_refused_until_the_schema_cache_is_loaded() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: Vec::new(),
        total: None,
    };
    let (status, body) = get(state(false, database), "/main/todos").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("PGRST002"), "{body}");
}

#[tokio::test]
async fn embedding_generates_correlated_subqueries() {
    let recorder = Recorder::default();
    let database = FakeDatabase {
        recorder: recorder.clone(),
        rows: vec![r#"{"ID":1,"projects":{"NAME":"a"}}"#.to_string()],
        total: None,
    };
    let (status, body) = get(
        state(true, database),
        "/main/todos?select=id,projects(name)",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"[{"ID":1,"projects":{"NAME":"a"}}]"#);
    let queries = recorder.queries();
    let sql = &queries[0].sql;
    assert!(
        sql.contains("'projects' VALUE JSON_QUERY((SELECT JSON_OBJECT('NAME' VALUE e1.\"NAME\" RETURNING CLOB)"),
        "{sql}"
    );
    assert!(sql.contains("FROM \"API\".\"PROJECTS\" e1"), "{sql}");
    assert!(
        sql.contains("WHERE e1.\"ID\" = t.\"PROJECT_ID\" AND ROWNUM = 1"),
        "{sql}"
    );
}

#[tokio::test]
async fn one_to_many_embeds_are_aggregated_with_their_own_paging() {
    let recorder = Recorder::default();
    let database = FakeDatabase {
        recorder: recorder.clone(),
        rows: Vec::new(),
        total: None,
    };
    let (status, _) = get(
        state(true, database),
        "/main/projects?select=id,todos(id)&todos.limit=2&todos.order=id.desc",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let queries = recorder.queries();
    let sql = &queries[0].sql;
    assert!(
        sql.contains("JSON_ARRAYAGG(a2.\"pgrst_json\" FORMAT JSON RETURNING CLOB)"),
        "{sql}"
    );
    // The order of an embedded resource belongs to its own subquery, so it has
    // to use the child alias (`e1`), not the parent one (`t`).
    assert!(sql.contains("ORDER BY e1.\"ID\" DESC"), "{sql}");
    assert!(sql.contains("FETCH NEXT 2 ROWS ONLY"), "{sql}");
}

#[tokio::test]
async fn aggregate_selects_are_translated_to_group_by() {
    let recorder = Recorder::default();
    let database = FakeDatabase {
        recorder: recorder.clone(),
        rows: vec![r#"{"PROJECT_ID":1,"total":3}"#.to_string()],
        total: None,
    };
    let (status, body) = get(
        state(true, database),
        "/main/todos?select=project_id,total:id.count()",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"[{"PROJECT_ID":1,"total":3}]"#);
    let queries = recorder.queries();
    assert!(
        queries[0].sql.contains("'total' VALUE COUNT(t.\"ID\")"),
        "{}",
        queries[0].sql
    );
    assert!(
        queries[0].sql.contains("GROUP BY t.\"PROJECT_ID\""),
        "{}",
        queries[0].sql
    );
}

#[tokio::test]
async fn parameters_for_resources_that_are_not_embedded_are_rejected() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: Vec::new(),
        total: None,
    };
    let (status, body) = get(state(true, database), "/main/todos?nope.id=eq.1").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("PGRST108"), "{body}");
}

#[tokio::test]
async fn the_root_document_describes_the_schema_cache() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: Vec::new(),
        total: None,
    };
    let request = Request::builder().uri("/main").body(Body::empty()).unwrap();
    let response = router(state(true, database))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let document: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(document["openapi"], "3.1.0");
    assert!(document["paths"]["/TODOS"]["get"]["responses"]["200"].is_object());
    assert!(document["components"]["schemas"]["TODOS"]["properties"]["ID"].is_object());
}

#[tokio::test]
async fn the_root_document_is_not_public_when_anonymous_access_is_disabled() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: Vec::new(),
        total: None,
    };
    let state = state_configured(true, database, |db| db.anon_role = None);
    let request = Request::builder().uri("/main").body(Body::empty()).unwrap();
    let response = router(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("PGRST302"), "{body}");
}

#[tokio::test]
async fn a_query_token_is_rejected_while_allow_query_token_is_off() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: Vec::new(),
        total: None,
    };
    let state = state_configured(true, database, |db| {
        db.anon_role = None;
    });
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &serde_json::json!({ "role": "admin" }),
        &jsonwebtoken::EncodingKey::from_secret(b"secret").unwrap(),
    )
    .unwrap();
    let request = Request::builder()
        .uri(format!("/main?access_token={token}"))
        .body(Body::empty())
        .unwrap();
    let response = router(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    // Rejected outright, not silently ignored into PGRST302.
    assert!(body.contains("PGRST304"), "{body}");
}

#[tokio::test]
async fn the_root_document_accepts_a_token_from_the_query_string_when_enabled() {
    let database = FakeDatabase {
        recorder: Recorder::default(),
        rows: Vec::new(),
        total: None,
    };
    let state = state_configured_full(
        true,
        database,
        |db| {
            db.anon_role = None;
        },
        |auth| auth.allow_query_token = true,
    );
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &serde_json::json!({ "role": "admin" }),
        &jsonwebtoken::EncodingKey::from_secret(b"secret").unwrap(),
    )
    .unwrap();
    let request = Request::builder()
        .uri(format!("/main?access_token={token}"))
        .body(Body::empty())
        .unwrap();
    let response = router(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
