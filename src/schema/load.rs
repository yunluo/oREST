//! Builds the schema cache from the data dictionary.
//!
//! [`load`] runs the queries in [`crate::schema::catalog`] and turns their JSON
//! rows into a [`SchemaCache`]. [`build`] does the same starting from JSON
//! documents, which keeps the tricky part (name resolution, keys, relationship
//! cardinality, routine signatures) unit-testable without a database.

use std::collections::HashMap;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::config::IdentifierCase;
use crate::db::DbSession;
use crate::error::ApiError;
use crate::schema::catalog;
use crate::schema::{
    Cardinality, Column, ColumnType, ParamMode, Relation, RelationKind, Relationship, Routine,
    RoutineParam, SchemaCache,
};

/// JSON documents returned by [`catalog::CatalogQueries`], one per row.
#[derive(Debug, Default, Clone)]
pub struct CatalogRows {
    pub relations: Vec<String>,
    pub columns: Vec<String>,
    pub primary_keys: Vec<String>,
    pub unique_constraints: Vec<String>,
    pub foreign_keys: Vec<String>,
    pub routines: Vec<String>,
    pub routine_signatures: Vec<String>,
}

/// Runs the data dictionary queries on `session` and builds the cache.
pub fn load(
    session: &mut dyn DbSession,
    schemas: &[String],
    identifier_case: IdentifierCase,
) -> Result<SchemaCache, ApiError> {
    let queries = catalog::queries(schemas);
    let mut rows = CatalogRows::default();
    for (label, query) in queries.labelled() {
        let outcome = session.fetch(query)?;
        let target = match label {
            "relations" => &mut rows.relations,
            "columns" => &mut rows.columns,
            "primary keys" => &mut rows.primary_keys,
            "unique constraints" => &mut rows.unique_constraints,
            "foreign keys" => &mut rows.foreign_keys,
            "routines" => &mut rows.routines,
            _ => &mut rows.routine_signatures,
        };
        *target = outcome.rows;
    }
    build(schemas, identifier_case, &rows)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct RelationRow {
    owner: String,
    table_name: String,
    relkind: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct ColumnRow {
    owner: String,
    table_name: String,
    column_name: String,
    data_type: String,
    #[allow(dead_code)]
    data_precision: Option<i32>,
    data_scale: Option<i32>,
    #[allow(dead_code)]
    char_length: Option<i32>,
    nullable: String,
    column_id: Option<i32>,
    #[allow(dead_code)]
    hidden_column: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct KeyRow {
    owner: String,
    table_name: String,
    column_name: String,
    position: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct UniqueRow {
    owner: String,
    table_name: String,
    constraint_name: String,
    column_name: String,
    position: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct ForeignKeyRow {
    source_schema: String,
    source_table: String,
    constraint_name: String,
    source_column: String,
    position: u32,
    target_schema: String,
    target_table: String,
    target_column: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct RoutineRow {
    owner: String,
    object_name: String,
    package_name: Option<String>,
    procedure_name: Option<String>,
    argument_name: Option<String>,
    position: Option<i32>,
    #[allow(dead_code)]
    sequence: Option<i32>,
    data_type: Option<String>,
    in_out: Option<String>,
    overload: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct SignatureRow {
    owner: String,
    object_name: String,
    package_name: Option<String>,
    procedure_name: Option<String>,
    object_type: Option<String>,
}

fn parse_rows<T: DeserializeOwned>(label: &str, rows: &[String]) -> Result<Vec<T>, ApiError> {
    rows.iter()
        .map(|row| {
            serde_json::from_str(row).map_err(|error| {
                ApiError::from_db(
                    None,
                    format!("cannot parse the {label} catalog rows: {error}"),
                    Some(row.clone()),
                )
            })
        })
        .collect()
}

/// Builds the cache out of already fetched catalog rows.
pub fn build(
    schemas: &[String],
    identifier_case: IdentifierCase,
    rows: &CatalogRows,
) -> Result<SchemaCache, ApiError> {
    let relation_rows: Vec<RelationRow> = parse_rows("relation", &rows.relations)?;
    let column_rows: Vec<ColumnRow> = parse_rows("column", &rows.columns)?;
    let key_rows: Vec<KeyRow> = parse_rows("primary key", &rows.primary_keys)?;
    let unique_rows: Vec<UniqueRow> = parse_rows("unique constraint", &rows.unique_constraints)?;
    let foreign_rows: Vec<ForeignKeyRow> = parse_rows("foreign key", &rows.foreign_keys)?;
    let routine_rows: Vec<RoutineRow> = parse_rows("routine", &rows.routines)?;
    let signature_rows: Vec<SignatureRow> =
        parse_rows("routine signature", &rows.routine_signatures)?;

    let mut cache = SchemaCache::new(schemas.to_vec(), identifier_case);

    // Relations and their columns.
    let mut relations: HashMap<(String, String), Relation> = HashMap::new();
    for row in relation_rows {
        let kind = match row.relkind.trim() {
            "TABLE" => RelationKind::Table,
            "VIEW" => RelationKind::View,
            "MATERIALIZED VIEW" => RelationKind::MaterializedView,
            other => {
                return Err(ApiError::from_db(
                    None,
                    format!(
                        "unknown relation kind '{other}' for {}.{}",
                        row.owner, row.table_name
                    ),
                    None,
                ));
            }
        };
        relations.insert(
            (row.owner.clone(), row.table_name.clone()),
            Relation {
                schema: row.owner,
                name: row.table_name,
                kind,
                columns: Vec::new(),
                primary_key: Vec::new(),
            },
        );
    }

    for row in column_rows {
        let Some(relation) = relations.get_mut(&(row.owner, row.table_name)) else {
            continue;
        };
        relation.columns.push(Column {
            name: row.column_name,
            data_type: ColumnType::from_oracle_type(&row.data_type, row.data_scale),
            type_name: row.data_type,
            nullable: row.nullable.eq_ignore_ascii_case("Y"),
            position: row.column_id.unwrap_or(0).max(0) as u32,
        });
    }

    // Primary keys, in key column order.
    let mut key_rows = key_rows;
    key_rows.sort_by_key(|row| row.position);
    for row in key_rows {
        if let Some(relation) = relations.get_mut(&(row.owner, row.table_name)) {
            relation.primary_key.push(row.column_name);
        }
    }

    // Unique column sets, used to tell one-to-one from many-to-one.
    let mut unique_sets: HashMap<(String, String), Vec<Vec<String>>> = HashMap::new();
    let mut unique_groups: HashMap<(String, String, String), Vec<(u32, String)>> = HashMap::new();
    for row in unique_rows {
        unique_groups
            .entry((row.owner, row.table_name, row.constraint_name))
            .or_default()
            .push((row.position, row.column_name));
    }
    for ((owner, table, _), mut group) in unique_groups {
        group.sort_by_key(|(position, _)| *position);
        unique_sets
            .entry((owner, table))
            .or_default()
            .push(sorted_names(group.into_iter().map(|(_, name)| name)));
    }

    for relation in relations.values_mut() {
        relation.columns.sort_by_key(|column| column.position);
        if !relation.primary_key.is_empty() {
            unique_sets
                .entry((relation.schema.clone(), relation.name.clone()))
                .or_default()
                .push(sorted_names(relation.primary_key.clone()));
        }
    }

    // Foreign keys, in both directions (PostgREST derives both from one edge).
    let mut foreign_groups: HashMap<(String, String, String), ForeignKey> = HashMap::new();
    for row in foreign_rows {
        let key = (
            row.source_schema.clone(),
            row.source_table.clone(),
            row.constraint_name.clone(),
        );
        let entry = foreign_groups.entry(key).or_insert_with(|| ForeignKey {
            source_schema: row.source_schema.clone(),
            source_table: row.source_table.clone(),
            constraint_name: row.constraint_name.clone(),
            target_schema: row.target_schema.clone(),
            target_table: row.target_table.clone(),
            columns: Vec::new(),
        });
        entry
            .columns
            .push((row.position, row.source_column, row.target_column));
    }

    let mut relationships = Vec::new();
    let mut foreign_keys: Vec<ForeignKey> = foreign_groups.into_values().collect();
    foreign_keys.sort_by(|a, b| {
        (&a.source_schema, &a.source_table, &a.constraint_name).cmp(&(
            &b.source_schema,
            &b.source_table,
            &b.constraint_name,
        ))
    });
    for key in foreign_keys {
        let mut columns = key.columns;
        columns.sort_by_key(|(position, _, _)| *position);
        // The two sides of a composite foreign key pair column by column, so
        // the constraint's position order has to be kept. Only the comparison
        // against the unique column sets is order insensitive.
        let source_columns: Vec<String> = columns
            .iter()
            .map(|(_, source, _)| source.clone())
            .collect();
        let target_columns: Vec<String> = columns
            .iter()
            .map(|(_, _, target)| target.clone())
            .collect();
        let unique = is_unique(
            &unique_sets,
            &key.source_schema,
            &key.source_table,
            &sorted_names(source_columns.clone()),
        );
        relationships.push(Relationship {
            constraint_name: key.constraint_name.clone(),
            source_schema: key.source_schema.clone(),
            source_table: key.source_table.clone(),
            source_columns: source_columns.clone(),
            target_schema: key.target_schema.clone(),
            target_table: key.target_table.clone(),
            target_columns: target_columns.clone(),
            cardinality: if unique {
                Cardinality::OneToOne
            } else {
                Cardinality::ManyToOne
            },
        });
        relationships.push(Relationship {
            constraint_name: key.constraint_name,
            source_schema: key.target_schema,
            source_table: key.target_table,
            source_columns: target_columns,
            target_schema: key.source_schema,
            target_table: key.source_table,
            target_columns: source_columns,
            cardinality: if unique {
                Cardinality::OneToOne
            } else {
                Cardinality::OneToMany
            },
        });
    }

    for relationship in relationships {
        cache.insert_relationship(relationship);
    }
    for relation in relations.into_values() {
        // Relations with no visible column cannot be queried or described.
        if !relation.columns.is_empty() {
            cache.insert_relation(relation);
        }
    }

    for routine in build_routines(routine_rows, signature_rows) {
        cache.insert_routine(routine);
    }

    Ok(cache)
}

struct ForeignKey {
    source_schema: String,
    source_table: String,
    constraint_name: String,
    target_schema: String,
    target_table: String,
    /// `(position, source column, target column)`.
    columns: Vec<(u32, String, String)>,
}

fn sorted_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut names: Vec<String> = names.into_iter().collect();
    names.sort();
    names.dedup();
    names
}

fn is_unique(
    unique_sets: &HashMap<(String, String), Vec<Vec<String>>>,
    schema: &str,
    table: &str,
    columns: &[String],
) -> bool {
    unique_sets
        .get(&(schema.to_string(), table.to_string()))
        .is_some_and(|sets| sets.iter().any(|set| set == columns))
}

fn build_routines(rows: Vec<RoutineRow>, signatures: Vec<SignatureRow>) -> Vec<Routine> {
    let signature_map: HashMap<(String, String, String, String), String> = signatures
        .into_iter()
        .filter_map(|row| {
            Some((
                (
                    row.owner,
                    row.object_name,
                    row.package_name.unwrap_or_default(),
                    row.procedure_name.unwrap_or_default(),
                ),
                row.object_type?,
            ))
        })
        .collect();

    // One entry per (owner, object, package, procedure, overload).
    type RoutineKey = (String, String, String, String, String);
    let mut groups: Vec<(RoutineKey, Vec<RoutineRow>)> = Vec::new();
    let mut index: HashMap<RoutineKey, usize> = HashMap::new();
    for row in rows {
        let key = (
            row.owner.clone(),
            row.object_name.clone(),
            row.package_name.clone().unwrap_or_default(),
            row.procedure_name.clone().unwrap_or_default(),
            row.overload.clone().unwrap_or_default(),
        );
        match index.get(&key) {
            Some(position) => groups[*position].1.push(row),
            None => {
                index.insert(key.clone(), groups.len());
                groups.push((key, vec![row]));
            }
        }
    }

    let mut routines = Vec::new();
    for ((owner, object_name, package_name, procedure_name, _overload), mut params) in groups {
        params.sort_by_key(|param| param.position.unwrap_or(i32::MAX));
        let return_type = params
            .iter()
            .find(|param| param.position == Some(0) && param.argument_name.is_none())
            .and_then(|param| param.data_type.clone());
        let parameters: Vec<RoutineParam> = params
            .iter()
            .filter(|param| param.argument_name.is_some() && param.position.unwrap_or(0) > 0)
            .map(|param| RoutineParam {
                name: param.argument_name.clone().unwrap_or_default(),
                type_name: param.data_type.clone().unwrap_or_default(),
                mode: match param.in_out.as_deref() {
                    Some("OUT") => ParamMode::Out,
                    Some("IN/OUT") => ParamMode::InOut,
                    _ => ParamMode::In,
                },
                position: param.position.unwrap_or(0).max(0) as u32,
            })
            .collect();

        let object_type = signature_map
            .get(&(
                owner.clone(),
                object_name.clone(),
                package_name.clone(),
                procedure_name.clone(),
            ))
            .map(String::as_str);
        let name = if package_name.is_empty() {
            object_name
        } else {
            procedure_name
        };
        if name.is_empty() {
            continue;
        }
        routines.push(Routine {
            schema: owner,
            package: (!package_name.is_empty()).then_some(package_name),
            name,
            params: parameters,
            is_procedure: match object_type {
                Some("PROCEDURE") => true,
                Some(_) => false,
                None => return_type.is_none(),
            },
            return_type,
        });
    }
    routines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(json: &[&str]) -> Vec<String> {
        json.iter().map(|row| row.to_string()).collect()
    }

    fn catalog() -> CatalogRows {
        CatalogRows {
            relations: rows(&[
                r#"{"OWNER":"API","TABLE_NAME":"TODOS","RELKIND":"TABLE"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"PROJECTS","RELKIND":"TABLE"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"TODOS_VIEW","RELKIND":"VIEW"}"#,
            ]),
            columns: rows(&[
                r#"{"OWNER":"API","TABLE_NAME":"PROJECTS","COLUMN_NAME":"ID","DATA_TYPE":"NUMBER","DATA_PRECISION":null,"DATA_SCALE":0,"CHAR_LENGTH":null,"NULLABLE":"N","COLUMN_ID":1,"HIDDEN_COLUMN":"NO"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"TODOS","COLUMN_NAME":"ID","DATA_TYPE":"NUMBER","DATA_PRECISION":null,"DATA_SCALE":0,"CHAR_LENGTH":null,"NULLABLE":"N","COLUMN_ID":1,"HIDDEN_COLUMN":"NO"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"TODOS","COLUMN_NAME":"TITLE","DATA_TYPE":"VARCHAR2","DATA_PRECISION":null,"DATA_SCALE":null,"CHAR_LENGTH":100,"NULLABLE":"Y","COLUMN_ID":2,"HIDDEN_COLUMN":"NO"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"TODOS","COLUMN_NAME":"PROJECT_ID","DATA_TYPE":"NUMBER","DATA_PRECISION":null,"DATA_SCALE":0,"CHAR_LENGTH":null,"NULLABLE":"Y","COLUMN_ID":3,"HIDDEN_COLUMN":"NO"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"TODOS_VIEW","COLUMN_NAME":"ID","DATA_TYPE":"NUMBER","DATA_PRECISION":null,"DATA_SCALE":0,"CHAR_LENGTH":null,"NULLABLE":"Y","COLUMN_ID":1,"HIDDEN_COLUMN":"NO"}"#,
            ]),
            primary_keys: rows(&[
                r#"{"OWNER":"API","TABLE_NAME":"PROJECTS","COLUMN_NAME":"ID","POSITION":1}"#,
                r#"{"OWNER":"API","TABLE_NAME":"TODOS","COLUMN_NAME":"ID","POSITION":1}"#,
            ]),
            unique_constraints: rows(&[]),
            foreign_keys: rows(&[
                r#"{"SOURCE_SCHEMA":"API","SOURCE_TABLE":"TODOS","CONSTRAINT_NAME":"FK_TODOS_PROJECT","SOURCE_COLUMN":"PROJECT_ID","POSITION":1,"TARGET_SCHEMA":"API","TARGET_TABLE":"PROJECTS","TARGET_COLUMN":"ID"}"#,
            ]),
            routines: rows(&[
                r#"{"OWNER":"API","OBJECT_NAME":"ADD_ONE","PACKAGE_NAME":null,"PROCEDURE_NAME":null,"ARGUMENT_NAME":null,"POSITION":0,"SEQUENCE":1,"DATA_TYPE":"NUMBER","IN_OUT":"OUT","OVERLOAD":null}"#,
                r#"{"OWNER":"API","OBJECT_NAME":"ADD_ONE","PACKAGE_NAME":null,"PROCEDURE_NAME":null,"ARGUMENT_NAME":"P_VALUE","POSITION":1,"SEQUENCE":2,"DATA_TYPE":"NUMBER","IN_OUT":"IN","OVERLOAD":null}"#,
            ]),
            routine_signatures: rows(&[
                r#"{"OWNER":"API","OBJECT_NAME":"ADD_ONE","PACKAGE_NAME":null,"PROCEDURE_NAME":null,"OBJECT_TYPE":"FUNCTION"}"#,
            ]),
        }
    }

    #[test]
    fn builds_relations_and_columns_in_position_order() {
        let cache = build(&["API".into()], IdentifierCase::Preserve, &catalog()).unwrap();
        let relation = cache.relation("API", "todos").unwrap();
        assert_eq!(relation.kind, RelationKind::Table);
        let names: Vec<&str> = relation
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        assert_eq!(names, vec!["ID", "TITLE", "PROJECT_ID"]);
        assert_eq!(relation.primary_key, vec!["ID"]);
        assert_eq!(relation.columns[1].data_type, ColumnType::Text);
        assert_eq!(
            cache.relation("API", "todos_view").unwrap().kind,
            RelationKind::View
        );
        // Relations without columns are not exposed.
        assert!(cache.relation("API", "MISSING").is_none());
    }

    #[test]
    fn derives_both_directions_of_a_foreign_key() {
        let cache = build(&["API".into()], IdentifierCase::Preserve, &catalog()).unwrap();
        let forward = cache
            .relationship("API", "TODOS", "PROJECTS", None)
            .unwrap();
        assert_eq!(forward.cardinality, Cardinality::ManyToOne);
        assert_eq!(forward.source_columns, vec!["PROJECT_ID"]);
        let reverse = cache
            .relationship("API", "PROJECTS", "TODOS", None)
            .unwrap();
        assert_eq!(reverse.cardinality, Cardinality::OneToMany);
        assert_eq!(reverse.target_columns, vec!["PROJECT_ID"]);
    }

    #[test]
    fn composite_foreign_keys_pair_their_columns_by_position() {
        // The two sides of a composite key are paired by the constraint's
        // POSITION, which is not the alphabetical order of either side; sorting
        // both lists independently used to pair A_ID with A_ID here.
        let catalog = CatalogRows {
            relations: rows(&[
                r#"{"OWNER":"API","TABLE_NAME":"CHILD","RELKIND":"TABLE"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"PARENT","RELKIND":"TABLE"}"#,
            ]),
            columns: rows(&[
                r#"{"OWNER":"API","TABLE_NAME":"CHILD","COLUMN_NAME":"A_ID","DATA_TYPE":"NUMBER","DATA_PRECISION":null,"DATA_SCALE":0,"CHAR_LENGTH":null,"NULLABLE":"N","COLUMN_ID":1,"HIDDEN_COLUMN":"NO"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"CHILD","COLUMN_NAME":"B_ID","DATA_TYPE":"NUMBER","DATA_PRECISION":null,"DATA_SCALE":0,"CHAR_LENGTH":null,"NULLABLE":"N","COLUMN_ID":2,"HIDDEN_COLUMN":"NO"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"PARENT","COLUMN_NAME":"Z_ID","DATA_TYPE":"NUMBER","DATA_PRECISION":null,"DATA_SCALE":0,"CHAR_LENGTH":null,"NULLABLE":"N","COLUMN_ID":1,"HIDDEN_COLUMN":"NO"}"#,
                r#"{"OWNER":"API","TABLE_NAME":"PARENT","COLUMN_NAME":"A_ID","DATA_TYPE":"NUMBER","DATA_PRECISION":null,"DATA_SCALE":0,"CHAR_LENGTH":null,"NULLABLE":"N","COLUMN_ID":2,"HIDDEN_COLUMN":"NO"}"#,
            ]),
            primary_keys: rows(&[
                r#"{"OWNER":"API","TABLE_NAME":"PARENT","COLUMN_NAME":"Z_ID","POSITION":1}"#,
                r#"{"OWNER":"API","TABLE_NAME":"PARENT","COLUMN_NAME":"A_ID","POSITION":2}"#,
            ]),
            unique_constraints: rows(&[]),
            foreign_keys: rows(&[
                r#"{"SOURCE_SCHEMA":"API","SOURCE_TABLE":"CHILD","CONSTRAINT_NAME":"FK_CHILD_PARENT","SOURCE_COLUMN":"A_ID","POSITION":1,"TARGET_SCHEMA":"API","TARGET_TABLE":"PARENT","TARGET_COLUMN":"Z_ID"}"#,
                r#"{"SOURCE_SCHEMA":"API","SOURCE_TABLE":"CHILD","CONSTRAINT_NAME":"FK_CHILD_PARENT","SOURCE_COLUMN":"B_ID","POSITION":2,"TARGET_SCHEMA":"API","TARGET_TABLE":"PARENT","TARGET_COLUMN":"A_ID"}"#,
            ]),
            routines: rows(&[]),
            routine_signatures: rows(&[]),
        };
        let cache = build(&["API".into()], IdentifierCase::Preserve, &catalog).unwrap();
        let forward = cache.relationship("API", "CHILD", "PARENT", None).unwrap();
        assert_eq!(forward.source_columns, vec!["A_ID", "B_ID"]);
        assert_eq!(forward.target_columns, vec!["Z_ID", "A_ID"]);
        let reverse = cache.relationship("API", "PARENT", "CHILD", None).unwrap();
        assert_eq!(reverse.source_columns, vec!["Z_ID", "A_ID"]);
        assert_eq!(reverse.target_columns, vec!["A_ID", "B_ID"]);
    }

    #[test]
    fn builds_routine_signatures() {
        let cache = build(&["API".into()], IdentifierCase::Preserve, &catalog()).unwrap();
        let routine = cache.routine("API", "ADD_ONE").unwrap();
        assert!(!routine.is_procedure);
        assert_eq!(routine.return_type.as_deref(), Some("NUMBER"));
        assert_eq!(routine.params.len(), 1);
        assert_eq!(routine.params[0].name, "P_VALUE");
        assert_eq!(routine.params[0].mode, ParamMode::In);
    }

    #[test]
    fn rejects_unparsable_rows() {
        let mut rows = catalog();
        rows.columns = vec!["not json".to_string()];
        let error = build(&["API".into()], IdentifierCase::Preserve, &rows).unwrap_err();
        assert!(
            error
                .message
                .contains("cannot parse the column catalog rows")
        );
    }
}
