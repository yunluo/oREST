//! Write (POST/PATCH/DELETE) plans.
//!
//! Oracle has no `INSERT ... RETURNING <json>` and the driver we use cannot
//! read `RETURNING`/OUT binds, so the write path is built around `ROWID`:
//!
//! * `PATCH`/`DELETE` first collect the `ROWID`s of the target rows in the
//!   request transaction, then run the DML restricted to those `ROWID`s, then
//!   read the JSON back for the rows that were just changed;
//! * `POST` reads the created rows back through the primary key values that
//!   were part of the payload.
//!
//! Everything PostgREST computes in a single statement therefore becomes two
//! or three statements on the same session, inside one transaction, which
//! keeps the semantics (rows matched once, consistent read) intact.

use serde_json::{Map, Value};

use crate::api::preferences::{Missing, Resolution};
use crate::api::range::RangeQuery;
use crate::error::ApiError;
use crate::plan::read::ReadPlan;
use crate::query::QueryParams;
use crate::schema::Relation;
use crate::schema::SchemaCache;
use crate::sql::BindValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationKind {
    Insert,
    Upsert,
    Update,
    Delete,
}

/// One row of a `POST` payload: its own column list, because a row that omits
/// a column has to fall back to the column default while its siblings may not.
#[derive(Debug, Clone)]
pub struct InsertRow {
    pub columns: Vec<String>,
    pub values: Vec<BindValue>,
    /// Primary key values, present only when the payload supplied all of them.
    pub key: Option<Vec<BindValue>>,
}

#[derive(Debug, Clone)]
pub struct WritePlan {
    pub kind: MutationKind,
    pub schema: String,
    pub relation: String,
    pub primary_key: Vec<String>,
    /// Column list and values of a `PATCH`.
    pub columns: Vec<String>,
    pub values: Vec<BindValue>,
    /// Rows of a `POST`.
    pub rows: Vec<InsertRow>,
    /// Conflict target of an upsert.
    pub conflict_columns: Vec<String>,
    /// `resolution=merge-duplicates` updates the conflicting row.
    pub update_on_conflict: bool,
    /// Columns of the target table, in declaration order. The SQL layer needs
    /// them to insert a payload object without any key (`POST {}`).
    pub table_columns: Vec<String>,
    /// Resolved filters, order and range that select the affected rows.
    pub target: ReadPlan,
    /// Shape of the JSON returned for `Prefer: return=representation`.
    pub returning: ReadPlan,
}

impl WritePlan {
    pub fn affected_rows_upper_bound(&self) -> Option<u64> {
        self.target.range.limit
    }
}

/// Builds the plan for `POST /{table}`.
pub fn build_insert(
    cache: &SchemaCache,
    relation: &Relation,
    params: &QueryParams,
    body: &Value,
    missing: Missing,
    nulls_stripped: bool,
) -> Result<WritePlan, ApiError> {
    let rows = insert_rows(relation, body, missing)?;
    let (target, returning) = plan_pair(cache, relation, params, nulls_stripped)?;
    Ok(WritePlan {
        kind: MutationKind::Insert,
        schema: relation.schema.clone(),
        relation: relation.name.clone(),
        primary_key: relation.primary_key.clone(),
        columns: Vec::new(),
        values: Vec::new(),
        rows,
        conflict_columns: Vec::new(),
        update_on_conflict: false,
        table_columns: table_columns(relation),
        target,
        returning,
    })
}

/// `Prefer` inputs of an upsert.
#[derive(Debug, Clone, Copy)]
pub struct UpsertOptions<'a> {
    pub missing: Missing,
    pub resolution: Resolution,
    pub on_conflict: Option<&'a [String]>,
}

/// Builds the plan for `POST /{table}` with `Prefer: resolution=...`.
pub fn build_upsert(
    cache: &SchemaCache,
    relation: &Relation,
    params: &QueryParams,
    body: &Value,
    options: UpsertOptions<'_>,
    nulls_stripped: bool,
) -> Result<WritePlan, ApiError> {
    let conflict_columns = match options.on_conflict {
        Some(columns) => columns
            .iter()
            .map(|column| resolve_column(relation, column).map(|found| found.name.clone()))
            .collect::<Result<Vec<_>, ApiError>>()?,
        None => relation.primary_key.clone(),
    };
    if conflict_columns.is_empty() {
        return Err(ApiError::not_implemented(
            "an upsert needs a primary key or an on_conflict target",
        ));
    }

    let mut rows = insert_rows(relation, body, options.missing)?;
    for row in &mut rows {
        for column in &conflict_columns {
            if !row.columns.iter().any(|present| present == column) {
                return Err(ApiError::invalid_body(format!(
                    "the '{column}' column of the conflict target is missing from the payload"
                )));
            }
        }
    }
    // `MERGE` uses one column list for the whole batch, so a batch whose rows
    // omit different columns cannot be expressed without turning the omitted
    // values into `NULL` - which would silently ignore `missing=default`. The
    // column order inside each JSON object does not matter: `build_merge`
    // looks every column up by name per row.
    if options.missing == Missing::ApplyDefaults && rows.len() > 1 {
        let reference = rows[0].columns.clone();
        let same_columns = |columns: &[String]| {
            columns.len() == reference.len()
                && columns.iter().all(|column| reference.contains(column))
        };
        if let Some(row) = rows.iter().find(|row| !same_columns(&row.columns)) {
            return Err(ApiError::invalid_body(format!(
                "all rows of an upsert must have the same columns, but one row has [{}] and another [{}]; use Prefer: missing=null to fill the missing columns",
                reference.join(", "),
                row.columns.join(", ")
            )));
        }
    }

    let (target, returning) = plan_pair(cache, relation, params, nulls_stripped)?;
    Ok(WritePlan {
        kind: MutationKind::Upsert,
        schema: relation.schema.clone(),
        relation: relation.name.clone(),
        primary_key: relation.primary_key.clone(),
        columns: conflict_columns
            .iter()
            .filter(|column| !rows.is_empty() && rows[0].columns.contains(column))
            .cloned()
            .collect(),
        values: Vec::new(),
        rows,
        conflict_columns,
        update_on_conflict: options.resolution == Resolution::MergeDuplicates,
        table_columns: table_columns(relation),
        target,
        returning,
    })
}

/// Builds the plan for `PATCH /{table}`.
pub fn build_update(
    cache: &SchemaCache,
    relation: &Relation,
    params: &QueryParams,
    body: &Value,
    nulls_stripped: bool,
) -> Result<WritePlan, ApiError> {
    let object = body.as_object().ok_or_else(|| {
        ApiError::invalid_body("Cannot PATCH with an array of objects or a non-object payload")
    })?;
    let (columns, values) = assign_columns(relation, object)?;
    let (target, returning) = plan_pair(cache, relation, params, nulls_stripped)?;
    Ok(WritePlan {
        kind: MutationKind::Update,
        schema: relation.schema.clone(),
        relation: relation.name.clone(),
        primary_key: relation.primary_key.clone(),
        columns,
        values,
        rows: Vec::new(),
        conflict_columns: Vec::new(),
        update_on_conflict: false,
        table_columns: table_columns(relation),
        target,
        returning,
    })
}

/// Builds the plan for `DELETE /{table}`.
pub fn build_delete(
    cache: &SchemaCache,
    relation: &Relation,
    params: &QueryParams,
    nulls_stripped: bool,
) -> Result<WritePlan, ApiError> {
    let (target, returning) = plan_pair(cache, relation, params, nulls_stripped)?;
    Ok(WritePlan {
        kind: MutationKind::Delete,
        schema: relation.schema.clone(),
        relation: relation.name.clone(),
        primary_key: relation.primary_key.clone(),
        columns: Vec::new(),
        values: Vec::new(),
        rows: Vec::new(),
        conflict_columns: Vec::new(),
        update_on_conflict: false,
        table_columns: table_columns(relation),
        target,
        returning,
    })
}

/// Columns a `POST {}` lists with `DEFAULT`. Virtual columns cannot be
/// inserted into at all (ORA-54013), so they stay out of the list.
fn table_columns(relation: &Relation) -> Vec<String> {
    relation
        .columns
        .iter()
        .filter(|column| !column.virtual_column)
        .map(|column| column.name.clone())
        .collect()
}

/// The same request resolved twice: once with the filters that select the
/// affected rows, once with only the shape of the returned JSON.
fn plan_pair(
    cache: &SchemaCache,
    relation: &Relation,
    params: &QueryParams,
    nulls_stripped: bool,
) -> Result<(ReadPlan, ReadPlan), ApiError> {
    let range = params.range_for(&[]).unwrap_or_default();
    // `db-max-rows` only caps reads: a mutation has to affect the rows the
    // filter matches (PostgREST skips `treeRestrictRange` for mutations too).
    let target = ReadPlan::build(cache, relation, params, range, None, nulls_stripped, None)?;
    let mut shape = params.clone();
    shape.filters.clear();
    shape.logic.clear();
    shape.order.clear();
    shape.ranges.clear();
    let returning = ReadPlan::build(
        cache,
        relation,
        &shape,
        RangeQuery::all(),
        None,
        nulls_stripped,
        None,
    )?;
    Ok((target, returning))
}

fn insert_rows(
    relation: &Relation,
    body: &Value,
    missing: Missing,
) -> Result<Vec<InsertRow>, ApiError> {
    let objects: Vec<&Map<String, Value>> = match body {
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_object().ok_or_else(|| {
                    ApiError::invalid_body("Expected a JSON object or array of objects")
                })
            })
            .collect::<Result<_, _>>()?,
        Value::Object(object) => vec![object],
        Value::Null => return Err(ApiError::invalid_body("Empty or invalid json")),
        _ => {
            return Err(ApiError::invalid_body(
                "Expected a JSON object or array of objects",
            ));
        }
    };

    let mut rows = Vec::with_capacity(objects.len());
    for object in &objects {
        let (columns, values) = assign_columns(relation, object)?;
        let key = primary_key_values(relation, &columns, &values);
        rows.push(InsertRow {
            columns,
            values,
            key,
        });
    }

    if missing == Missing::ApplyNulls {
        // Every column that appears in the batch must be present in every row,
        // otherwise the database would use the column default.
        let mut all_columns: Vec<String> = Vec::new();
        for row in &rows {
            for column in &row.columns {
                if !all_columns.contains(column) {
                    all_columns.push(column.clone());
                }
            }
        }
        for row in &mut rows {
            for column in &all_columns {
                if !row.columns.contains(column) {
                    row.columns.push(column.clone());
                    row.values.push(BindValue::Null);
                }
            }
            row.key = primary_key_values(relation, &row.columns, &row.values);
        }
    }
    Ok(rows)
}

fn primary_key_values(
    relation: &Relation,
    columns: &[String],
    values: &[BindValue],
) -> Option<Vec<BindValue>> {
    if relation.primary_key.is_empty() {
        return None;
    }
    let mut key = Vec::with_capacity(relation.primary_key.len());
    for primary_key in &relation.primary_key {
        let index = columns.iter().position(|column| column == primary_key)?;
        key.push(values.get(index)?.clone());
    }
    Some(key)
}

fn assign_columns(
    relation: &Relation,
    object: &Map<String, Value>,
) -> Result<(Vec<String>, Vec<BindValue>), ApiError> {
    let mut columns = Vec::with_capacity(object.len());
    let mut values = Vec::with_capacity(object.len());
    for (key, value) in object {
        let column = resolve_column(relation, key)?;
        columns.push(column.name.clone());
        values.push(BindValue::from_json(value));
    }
    Ok((columns, values))
}

fn resolve_column<'a>(
    relation: &'a Relation,
    name: &str,
) -> Result<&'a crate::schema::Column, ApiError> {
    relation
        .columns
        .iter()
        .find(|column| column.name == name)
        .or_else(|| {
            relation
                .columns
                .iter()
                .find(|column| column.name.eq_ignore_ascii_case(name))
        })
        .ok_or_else(|| ApiError::column_not_found(&relation.name, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::IdentifierCase;
    use crate::schema::{Column, ColumnType, RelationKind};

    fn column(name: &str) -> Column {
        Column {
            name: name.to_string(),
            data_type: ColumnType::Text,
            type_name: "VARCHAR2".to_string(),
            nullable: true,
            position: 1,
            virtual_column: false,
        }
    }

    fn cache() -> SchemaCache {
        let mut cache = SchemaCache::new(vec!["API".into()], IdentifierCase::Preserve);
        cache.insert_relation(Relation {
            schema: "API".into(),
            name: "TODOS".into(),
            kind: RelationKind::Table,
            columns: vec![column("ID"), column("TITLE")],
            primary_key: vec!["ID".into()],
        });
        cache
    }

    fn body(json: &str) -> Value {
        serde_json::from_str(json).unwrap()
    }

    fn params(query: &str) -> QueryParams {
        let pairs: Vec<(String, Option<String>)> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap();
                (key.to_string(), Some(value.to_string()))
            })
            .collect();
        QueryParams::parse(&pairs).unwrap()
    }

    #[test]
    fn insert_rows_keep_their_own_column_lists() {
        let cache = cache();
        let relation = cache.relation("API", "todos").unwrap();
        let plan = build_insert(
            &cache,
            relation,
            &params(""),
            &body(r#"[{"id":1,"title":"a"},{"id":2}]"#),
            Missing::ApplyDefaults,
            false,
        )
        .unwrap();
        assert_eq!(plan.rows.len(), 2);
        assert_eq!(plan.rows[0].columns, vec!["ID", "TITLE"]);
        assert_eq!(plan.rows[1].columns, vec!["ID"]);
        assert_eq!(
            plan.rows[0].key,
            Some(vec![BindValue::Number("1".to_string())])
        );
    }

    #[test]
    fn missing_null_fills_absent_columns() {
        let cache = cache();
        let relation = cache.relation("API", "todos").unwrap();
        let plan = build_insert(
            &cache,
            relation,
            &params(""),
            &body(r#"[{"id":1,"title":"a"},{"id":2}]"#),
            Missing::ApplyNulls,
            false,
        )
        .unwrap();
        assert_eq!(plan.rows[1].columns, vec!["ID", "TITLE"]);
        assert_eq!(plan.rows[1].values[1], BindValue::Null);
    }

    #[test]
    fn unknown_columns_are_reported() {
        let cache = cache();
        let relation = cache.relation("API", "todos").unwrap();
        let err = build_insert(
            &cache,
            relation,
            &params(""),
            &body(r#"{"nope":1}"#),
            Missing::ApplyDefaults,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, "PGRST204");
    }

    #[test]
    fn insert_without_primary_key_values_has_no_key() {
        let cache = cache();
        let relation = cache.relation("API", "todos").unwrap();
        let plan = build_insert(
            &cache,
            relation,
            &params(""),
            &body(r#"{"title":"a"}"#),
            Missing::ApplyDefaults,
            false,
        )
        .unwrap();
        assert!(plan.rows[0].key.is_none());
    }

    #[test]
    fn upsert_uses_the_conflict_target_or_the_primary_key() {
        let cache = cache();
        let relation = cache.relation("API", "todos").unwrap();
        let plan = build_upsert(
            &cache,
            relation,
            &params("on_conflict=title"),
            &body(r#"{"id":1,"title":"a"}"#),
            UpsertOptions {
                missing: Missing::ApplyDefaults,
                resolution: Resolution::MergeDuplicates,
                on_conflict: Some(&["title".to_string()]),
            },
            false,
        )
        .unwrap();
        assert_eq!(plan.conflict_columns, vec!["TITLE"]);
        assert!(plan.update_on_conflict);

        let ignored = build_upsert(
            &cache,
            relation,
            &params(""),
            &body(r#"{"id":1}"#),
            UpsertOptions {
                missing: Missing::ApplyDefaults,
                resolution: Resolution::IgnoreDuplicates,
                on_conflict: None,
            },
            false,
        )
        .unwrap();
        assert_eq!(ignored.conflict_columns, vec!["ID"]);
        assert!(!ignored.update_on_conflict);
    }

    #[test]
    fn upserts_reject_batches_with_different_columns() {
        let cache = cache();
        let relation = cache.relation("API", "todos").unwrap();
        let payload = body(r#"[{"id":1,"title":"a"},{"id":2}]"#);
        let err = build_upsert(
            &cache,
            relation,
            &params(""),
            &payload,
            UpsertOptions {
                missing: Missing::ApplyDefaults,
                resolution: Resolution::MergeDuplicates,
                on_conflict: None,
            },
            false,
        )
        .unwrap_err();
        // `MERGE` has a single column list, so filling the missing column with
        // `NULL` would silently break `missing=default`.
        assert_eq!(err.code, "PGRST102");

        // The same column set in a different key order is still one MERGE
        // shape, because `build_merge` resolves columns by name per row.
        let plan = build_upsert(
            &cache,
            relation,
            &params(""),
            &body(r#"[{"id":1,"title":"a"},{"title":"b","id":2}]"#),
            UpsertOptions {
                missing: Missing::ApplyDefaults,
                resolution: Resolution::MergeDuplicates,
                on_conflict: None,
            },
            false,
        )
        .unwrap();
        assert_eq!(plan.rows[1].columns, vec!["TITLE", "ID"]);

        // `missing=null` pads the row instead, so the batch is expressible.
        let plan = build_upsert(
            &cache,
            relation,
            &params(""),
            &payload,
            UpsertOptions {
                missing: Missing::ApplyNulls,
                resolution: Resolution::MergeDuplicates,
                on_conflict: None,
            },
            false,
        )
        .unwrap();
        assert_eq!(plan.rows[1].columns, vec!["ID", "TITLE"]);
        assert_eq!(plan.rows[1].values[1], BindValue::Null);
    }

    #[test]
    fn the_plan_carries_the_table_columns_for_an_empty_payload() {
        let cache = cache();
        let relation = cache.relation("API", "todos").unwrap();
        let plan = build_insert(
            &cache,
            relation,
            &params(""),
            &body("{}"),
            Missing::ApplyDefaults,
            false,
        )
        .unwrap();
        assert_eq!(plan.rows[0].columns, Vec::<String>::new());
        assert_eq!(plan.table_columns, vec!["ID", "TITLE"]);
    }

    #[test]
    fn virtual_columns_are_not_part_of_the_default_insert_list() {
        let mut cache = cache();
        let mut virtual_column = column("FULL_TITLE");
        virtual_column.virtual_column = true;
        cache.insert_relation(Relation {
            schema: "API".into(),
            name: "TODOS".into(),
            kind: RelationKind::Table,
            columns: vec![column("ID"), column("TITLE"), virtual_column],
            primary_key: vec!["ID".into()],
        });
        let relation = cache.relation("API", "todos").unwrap();
        let plan = build_insert(
            &cache,
            relation,
            &params(""),
            &body("{}"),
            Missing::ApplyDefaults,
            false,
        )
        .unwrap();
        assert_eq!(plan.table_columns, vec!["ID", "TITLE"]);
        // The virtual column is still readable.
        assert_eq!(relation.columns.len(), 3);
    }

    #[test]
    fn patch_rejects_arrays() {
        let cache = cache();
        let relation = cache.relation("API", "todos").unwrap();
        let err = build_update(&cache, relation, &params(""), &body("[]"), false).unwrap_err();
        assert_eq!(err.code, "PGRST102");
    }

    #[test]
    fn filters_are_resolved_for_the_target_but_not_for_the_shape() {
        let cache = cache();
        let relation = cache.relation("API", "todos").unwrap();
        let plan = build_delete(&cache, relation, &params("id=eq.1&limit=3"), true).unwrap();
        assert_eq!(plan.target.filters.len(), 1);
        assert_eq!(plan.target.range.limit, Some(3));
        assert!(plan.returning.filters.is_empty());
        assert_eq!(plan.returning.range, RangeQuery::all());
        assert!(plan.returning.nulls_stripped);
    }
}
