//! OpenAPI document generated from the schema cache.
//!
//! Mirrors PostgREST's root endpoint: one path per table/view and per routine,
//! one schema per relation, and the query parameters that every resource
//! accepts. `openapi-mode=disabled` short-circuits before this module is
//! reached (PGRST126); `follow-privileges` and `ignore-privileges` produce the
//! same document because the schema cache itself is built from what the
//! connecting user can see in the data dictionary.

use serde_json::{Map, Value, json};

use crate::config::DbConfig;
use crate::queries::{Queries, ScriptInfo};
use crate::schema::{Column, ColumnType, Relation, Routine, SchemaCache};

pub fn document(
    cache: &SchemaCache,
    queries: &Queries,
    version: &str,
    server_url: &str,
    db_config: &DbConfig,
) -> Value {
    let mut paths = Map::new();
    let mut schemas = Map::new();

    let mut relations: Vec<&Relation> = cache.relations().collect();
    relations.sort_by(|a, b| (&a.name, &a.schema).cmp(&(&b.name, &b.schema)));
    for relation in relations {
        paths.insert(path_of(relation), relation_path(relation));
        schemas.insert(relation.name.clone(), relation_schema(relation));
    }

    let mut routines: Vec<&Routine> = cache.routines().collect();
    routines.sort_by_key(|routine| routine.url_name());
    for routine in routines {
        paths.insert(
            format!("/rpc/{}", routine.url_name()),
            routine_path(routine),
        );
    }

    // Query scripts are listed only when the caller may execute them, so the
    // document keeps following privileges like the rest of it.
    for script in queries.list() {
        paths.insert(script_path(&script), script_document(&script));
    }

    // The document describes what the database actually serves, so the
    // disabled methods are dropped from every path; a path left without any
    // operation disappears entirely (OpenAPI requires at least one).
    let operations = ["get", "head", "post", "patch", "put", "delete"];
    for (_, item) in paths.iter_mut() {
        let Some(operations_map) = item.as_object_mut() else {
            continue;
        };
        for operation in operations {
            if db_config.disables_method(&operation.to_ascii_uppercase()) {
                operations_map.remove(operation);
            }
        }
    }
    paths.retain(|_, item| {
        item.as_object()
            .is_none_or(|operations| !operations.is_empty())
    });

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "orest",
            "version": version,
            "description": "A PostgREST-compatible API server for Oracle Database",
        },
        "servers": [{"url": server_url}],
        "paths": paths,
        "components": {
            "schemas": schemas,
            "parameters": common_parameters(),
        },
    })
}

fn path_of(relation: &Relation) -> String {
    format!("/{}", relation.name)
}

fn script_path(script: &ScriptInfo) -> String {
    format!("/_QUERIES/{}/{}", script.location, script.name)
}

/// A script's parameters are the ones it binds, which cannot be known without
/// reading the file, so the operation documents the contract instead: the
/// response is an array of the script's JSON documents.
fn script_document(script: &ScriptInfo) -> Value {
    json!({
        "get": {
            "summary": format!("Query script {}/{}", script.location, script.name),
            "description": "A read-only SQL script. Query parameters are bound by the script.",
            "responses": {
                "200": {
                    "description": "OK",
                    "content": {"application/json": {"schema": {"type": "array", "items": {"type": "object"}}}}
                },
                "400": {"description": "Missing or invalid script parameter"},
                "403": {"description": "Not permitted by queries-scripts"},
                "404": {"description": "Unknown script"}
            }
        }
    })
}

fn relation_path(relation: &Relation) -> Value {
    let summary = format!(
        "{}.{} ({})",
        relation.schema,
        relation.name,
        match relation.kind {
            crate::schema::RelationKind::Table => "table",
            crate::schema::RelationKind::View => "view",
            crate::schema::RelationKind::MaterializedView => "materialized view",
        }
    );
    let reference = json!({"$ref": format!("#/components/schemas/{}", relation.name)});
    let parameters = json!([
        {"$ref": "#/components/parameters/select"},
        {"$ref": "#/components/parameters/order"},
        {"$ref": "#/components/parameters/limit"},
        {"$ref": "#/components/parameters/offset"},
        {"$ref": "#/components/parameters/prefer"},
    ]);
    json!({
        "get": {
            "summary": summary,
            "parameters": parameters,
            "responses": {
                "200": {
                    "description": "OK",
                    "content": {"application/json": {"schema": {"type": "array", "items": reference}}}
                }
            }
        },
        "post": {
            "summary": summary,
            "parameters": parameters,
            "requestBody": {
                "required": true,
                "content": {"application/json": {"schema": {"oneOf": [reference, {"type": "array", "items": reference}]}}}
            },
            "responses": {
                "201": {"description": "Created"},
                "400": {"description": "Invalid payload"}
            }
        },
        "patch": {
            "summary": summary,
            "parameters": parameters,
            "requestBody": {
                "required": true,
                "content": {"application/json": {"schema": reference}}
            },
            "responses": {
                "200": {"description": "OK"},
                "204": {"description": "No content"}
            }
        },
        "delete": {
            "summary": summary,
            "parameters": parameters,
            "responses": {
                "200": {"description": "OK"},
                "204": {"description": "No content"}
            }
        }
    })
}

fn relation_schema(relation: &Relation) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for column in &relation.columns {
        properties.insert(column.name.clone(), column_schema(column));
        if !column.nullable {
            required.push(Value::String(column.name.clone()));
        }
    }
    let mut schema = json!({
        "type": "object",
        "properties": properties,
    });
    if !required.is_empty() {
        schema["required"] = Value::Array(required);
    }
    if !relation.primary_key.is_empty() {
        schema["x-primary-key"] = json!(relation.primary_key);
    }
    schema
}

fn column_schema(column: &Column) -> Value {
    match &column.data_type {
        ColumnType::Integer => json!({"type": "integer"}),
        ColumnType::Number => json!({"type": "number"}),
        ColumnType::Text => json!({"type": "string"}),
        ColumnType::Boolean => json!({"type": "boolean"}),
        ColumnType::Date => json!({"type": "string", "format": "date"}),
        ColumnType::Timestamp | ColumnType::TimestampTz => {
            json!({"type": "string", "format": "date-time"})
        }
        ColumnType::Json => json!({}),
        ColumnType::Binary => json!({"type": "string", "format": "byte"}),
        ColumnType::Other(name) => json!({"type": "string", "x-oracle-type": name}),
    }
}

fn routine_path(routine: &Routine) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for param in &routine.params {
        properties.insert(param.name.clone(), json!({"type": "string"}));
        required.push(Value::String(param.name.clone()));
    }
    let mut request_schema = json!({"type": "object", "properties": properties});
    if !required.is_empty() {
        request_schema["required"] = Value::Array(required);
    }
    json!({
        "post": {
            "summary": format!("{}.{}()", routine.schema, routine.url_name()),
            "requestBody": {
                "content": {"application/json": {"schema": request_schema}}
            },
            "responses": {
                "200": {"description": "OK"},
                "204": {"description": "No content"}
            }
        }
    })
}

fn common_parameters() -> Value {
    json!({
        "select": {
            "name": "select",
            "in": "query",
            "description": "Columns to return, with embedded resources",
            "schema": {"type": "string"}
        },
        "order": {
            "name": "order",
            "in": "query",
            "description": "Sorting, e.g. `id.desc.nullslast`",
            "schema": {"type": "string"}
        },
        "limit": {
            "name": "limit",
            "in": "query",
            "schema": {"type": "integer", "minimum": 0}
        },
        "offset": {
            "name": "offset",
            "in": "query",
            "schema": {"type": "integer", "minimum": 0}
        },
        "prefer": {
            "name": "Prefer",
            "in": "header",
            "schema": {"type": "string"}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DbConfig, IdentifierCase};
    use crate::schema::{ParamMode, RelationKind, RoutineParam};

    fn document_of(db_config: &DbConfig) -> Value {
        document(&cache(), &Queries::disabled(), "0.1.0", "/main", db_config)
    }

    fn cache() -> SchemaCache {
        let mut cache = SchemaCache::new(vec!["API".into()], IdentifierCase::Preserve);
        cache.insert_relation(Relation {
            schema: "API".into(),
            name: "TODOS".into(),
            kind: RelationKind::Table,
            columns: vec![
                Column {
                    name: "ID".into(),
                    data_type: ColumnType::Integer,
                    type_name: "NUMBER".into(),
                    nullable: false,
                    position: 1,
                    virtual_column: false,
                },
                Column {
                    name: "DONE_AT".into(),
                    data_type: ColumnType::Timestamp,
                    type_name: "TIMESTAMP".into(),
                    nullable: true,
                    position: 2,
                    virtual_column: false,
                },
            ],
            primary_key: vec!["ID".into()],
        });
        cache.insert_routine(Routine {
            schema: "API".into(),
            package: None,
            name: "ADD_ONE".into(),
            params: vec![RoutineParam {
                name: "P_VALUE".into(),
                type_name: "NUMBER".into(),
                mode: ParamMode::In,
                position: 1,
            }],
            return_type: Some("NUMBER".into()),
            is_procedure: false,
        });
        cache
    }

    #[test]
    fn describes_tables_and_routines() {
        let document = document_of(&DbConfig::default());
        assert_eq!(document["openapi"], "3.1.0");
        assert_eq!(document["info"]["version"], "0.1.0");
        assert!(document["paths"]["/TODOS"]["get"].is_object());
        assert!(document["paths"]["/TODOS"]["post"]["requestBody"].is_object());
        assert!(document["paths"]["/rpc/ADD_ONE"]["post"].is_object());
        // Without a queries directory there is nothing to list.
        assert!(document["paths"].get("/_QUERIES/reports/active").is_none());
    }

    #[test]
    fn disabled_methods_disappear_from_the_document() {
        let mut db_config = DbConfig::default();
        db_config.disabled_methods = vec!["DELETE".to_string()];
        let document = document_of(&db_config);
        assert!(document["paths"]["/TODOS"]["delete"].is_null());
        assert!(document["paths"]["/TODOS"]["get"].is_object());
        assert!(document["paths"]["/TODOS"]["post"].is_object());

        // Disabling every operation of a path removes the path itself.
        let mut db_config = DbConfig::default();
        db_config.disabled_methods = vec!["GET".to_string(), "POST".to_string()];
        let document = document_of(&db_config);
        assert!(document["paths"].get("/rpc/ADD_ONE").is_none());
    }

    #[test]
    fn schemas_follow_oracle_types() {
        let document = document_of(&DbConfig::default());
        let schema = &document["components"]["schemas"]["TODOS"];
        assert_eq!(schema["properties"]["ID"]["type"], "integer");
        assert_eq!(schema["properties"]["DONE_AT"]["format"], "date-time");
        assert_eq!(schema["required"], json!(["ID"]));
        assert_eq!(schema["x-primary-key"], json!(["ID"]));
    }

    #[test]
    fn common_parameters_are_shared() {
        let document = document_of(&DbConfig::default());
        let parameters = &document["components"]["parameters"];
        assert_eq!(parameters["limit"]["schema"]["type"], "integer");
        assert_eq!(parameters["prefer"]["in"], "header");
    }
}
