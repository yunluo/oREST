//! OpenAPI document generated from the schema cache.
//!
//! Mirrors PostgREST's root endpoint: one path per table/view and per routine,
//! one schema per relation, and the query parameters that every resource
//! accepts. `openapi-mode=disabled` short-circuits before this module is
//! reached (PGRST126); `follow-privileges` and `ignore-privileges` produce the
//! same document because the schema cache itself is built from what the
//! connecting user can see in the data dictionary.

use serde_json::{Map, Value, json};

use crate::schema::{Column, ColumnType, Relation, Routine, SchemaCache};

pub fn document(cache: &SchemaCache, version: &str) -> Value {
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

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "orest",
            "version": version,
            "description": "A PostgREST-compatible API server for Oracle Database",
        },
        "servers": [{"url": "/"}],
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
    use crate::config::IdentifierCase;
    use crate::schema::{ParamMode, RelationKind, RoutineParam};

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
                },
                Column {
                    name: "DONE_AT".into(),
                    data_type: ColumnType::Timestamp,
                    type_name: "TIMESTAMP".into(),
                    nullable: true,
                    position: 2,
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
        let document = document(&cache(), "0.1.0");
        assert_eq!(document["openapi"], "3.1.0");
        assert_eq!(document["info"]["version"], "0.1.0");
        assert!(document["paths"]["/TODOS"]["get"].is_object());
        assert!(document["paths"]["/TODOS"]["post"]["requestBody"].is_object());
        assert!(document["paths"]["/rpc/ADD_ONE"]["post"].is_object());
    }

    #[test]
    fn schemas_follow_oracle_types() {
        let document = document(&cache(), "0.1.0");
        let schema = &document["components"]["schemas"]["TODOS"];
        assert_eq!(schema["properties"]["ID"]["type"], "integer");
        assert_eq!(schema["properties"]["DONE_AT"]["format"], "date-time");
        assert_eq!(schema["required"], json!(["ID"]));
        assert_eq!(schema["x-primary-key"], json!(["ID"]));
    }

    #[test]
    fn common_parameters_are_shared() {
        let document = document(&cache(), "0.1.0");
        let parameters = &document["components"]["parameters"];
        assert_eq!(parameters["limit"]["schema"]["type"], "integer");
        assert_eq!(parameters["prefer"]["in"], "header");
    }
}
