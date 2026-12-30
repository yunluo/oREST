//! SQL for the write path.
//!
//! Oracle has neither multi-row `VALUES` nor `ON CONFLICT`, so:
//!
//! * a multi-row `POST` becomes `INSERT ALL INTO ... SELECT 1 FROM DUAL`;
//! * an upsert becomes `MERGE INTO ... USING (SELECT ... FROM DUAL)`;
//! * `PATCH`/`DELETE` target the `ROWID`s collected beforehand, which keeps
//!   them immune to the row changing underneath the filter between the read
//!   and the write.

use std::fmt::Write as _;

use crate::error::ApiError;
use crate::plan::write::InsertRow;
use crate::sql::ident::{self, quote};
use crate::sql::{BindValue, SqlQuery};

#[derive(Default)]
struct Binds {
    values: Vec<BindValue>,
}

impl Binds {
    fn bind(&mut self, value: BindValue) -> String {
        self.values.push(value);
        format!(":{}", self.values.len())
    }
}

/// `None` means "nothing to execute" (an empty `POST` array).
///
/// `table_columns` are the columns of the target table, needed for a payload
/// object without any key (`POST {}`): Oracle has no `DEFAULT VALUES` form, so
/// every column is listed with the `DEFAULT` keyword instead, which is what
/// keeps the column defaults coming from the database.
pub fn build_insert(
    schema: &str,
    relation: &str,
    table_columns: &[String],
    rows: &[InsertRow],
) -> Result<Option<SqlQuery>, ApiError> {
    if rows.is_empty() {
        return Ok(None);
    }
    let target = ident::qualified(schema, relation);
    let mut binds = Binds::default();

    if rows.len() == 1 {
        let (columns, placeholders) = insert_row(&rows[0], table_columns, &mut binds)?;
        return Ok(Some(SqlQuery::plain(
            format!("INSERT INTO {target} ({columns}) VALUES ({placeholders})"),
            binds.values,
        )));
    }

    let mut sql = String::from("INSERT ALL");
    for row in rows {
        let (columns, placeholders) = insert_row(row, table_columns, &mut binds)?;
        let _ = write!(sql, " INTO {target} ({columns}) VALUES ({placeholders})");
    }
    sql.push_str(" SELECT 1 FROM DUAL");
    Ok(Some(SqlQuery::plain(sql, binds.values)))
}

/// Column list and placeholder list of one inserted row.
fn insert_row(
    row: &InsertRow,
    table_columns: &[String],
    binds: &mut Binds,
) -> Result<(String, String), ApiError> {
    if !row.columns.is_empty() {
        let placeholders: Vec<String> = row
            .values
            .iter()
            .map(|value| binds.bind(value.clone()))
            .collect();
        return Ok((render_columns(&row.columns), placeholders.join(", ")));
    }
    if table_columns.is_empty() {
        return Err(ApiError::invalid_body(
            "the table has no column to insert a default value into",
        ));
    }
    let defaults: Vec<String> = table_columns
        .iter()
        .map(|_| "DEFAULT".to_string())
        .collect();
    Ok((render_columns(table_columns), defaults.join(", ")))
}

/// `MERGE` implements both `resolution=merge-duplicates` (update + insert) and
/// `resolution=ignore-duplicates` (insert only).
pub fn build_merge(
    schema: &str,
    relation: &str,
    rows: &[InsertRow],
    conflict_columns: &[String],
    update_on_conflict: bool,
) -> Result<Option<SqlQuery>, ApiError> {
    if rows.is_empty() {
        return Ok(None);
    }
    let target = ident::qualified(schema, relation);
    let mut binds = Binds::default();

    // The USING clause needs the conflict columns, so every row must carry the
    // union of the batch's columns; callers guarantee that for upserts.
    let columns: Vec<String> = {
        let mut all: Vec<String> = Vec::new();
        for row in rows {
            for column in &row.columns {
                if !all.contains(column) {
                    all.push(column.clone());
                }
            }
        }
        all
    };
    if !conflict_columns
        .iter()
        .all(|column| columns.contains(column))
    {
        return Err(ApiError::invalid_body(
            "the conflict target columns must be present in every row of an upsert",
        ));
    }

    let mut selects = Vec::with_capacity(rows.len());
    for row in rows {
        let mut parts = Vec::with_capacity(columns.len());
        for column in &columns {
            // A row that misses a column would have to be filled with `NULL`,
            // which silently defeats `Prefer: missing=default`; the plan layer
            // rejects such a batch, so this is the last line of defence.
            let index = row
                .columns
                .iter()
                .position(|present| present == column)
                .ok_or_else(|| {
                    ApiError::invalid_body(format!(
                        "the '{column}' column is missing from one row of the upsert; every row must have the same columns"
                    ))
                })?;
            let value = merge_bind_value(row.values.get(index).cloned().unwrap_or(BindValue::Null));
            let placeholder = binds.bind(value);
            parts.push(format!("{placeholder} AS {}", quote(column)));
        }
        selects.push(format!("SELECT {} FROM DUAL", parts.join(", ")));
    }

    let on: Vec<String> = conflict_columns
        .iter()
        .map(|column| format!("t.{} = s.{}", quote(column), quote(column)))
        .collect();

    let mut sql = format!(
        "MERGE INTO {target} t USING ({}) s ON ({})",
        selects.join(" UNION ALL "),
        on.join(" AND ")
    );
    if update_on_conflict {
        // Oracle rejects updating a column referenced in the ON clause
        // (ORA-38104), so the conflict target columns are not reassigned.
        let assignments: Vec<String> = columns
            .iter()
            .filter(|column| !conflict_columns.contains(column))
            .map(|column| format!("t.{} = s.{}", quote(column), quote(column)))
            .collect();
        if assignments.is_empty() {
            return Err(ApiError::invalid_body(
                "a merge-duplicates upsert needs at least one non-conflict column to update",
            ));
        }
        let _ = write!(
            sql,
            " WHEN MATCHED THEN UPDATE SET {}",
            assignments.join(", ")
        );
    }
    let _ = write!(
        sql,
        " WHEN NOT MATCHED THEN INSERT ({}) VALUES ({})",
        render_columns(&columns),
        columns
            .iter()
            .map(|column| format!("s.{}", quote(column)))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(Some(SqlQuery::plain(sql, binds.values)))
}

/// A `MERGE ... USING (SELECT ... UNION ALL SELECT ...)` needs every branch's
/// corresponding expression to share one datatype; Oracle raises `ORA-01790`
/// otherwise. Binds are typed by the driver (`NUMBER` for whole numbers that
/// fit an `i64`, `VARCHAR2` for text and `NULL`), so a batch mixing `1`, `1.5`
/// and `null` in one column would split into both types. Every MERGE value is
/// therefore bound as text, which is one type across all branches; the session
/// pins `NLS_NUMERIC_CHARACTERS` and the ISO date/timestamp formats, so the
/// implicit conversion back to the column type stays exact.
fn merge_bind_value(value: BindValue) -> BindValue {
    match value {
        BindValue::Bool(flag) => BindValue::Text(if flag { "1" } else { "0" }.to_string()),
        BindValue::Number(number) => BindValue::Text(number),
        other => other,
    }
}

pub fn build_update(
    schema: &str,
    relation: &str,
    columns: &[String],
    values: &[BindValue],
    rowids: &[String],
) -> Result<SqlQuery, ApiError> {
    if columns.is_empty() {
        return Err(ApiError::invalid_body("no columns to update"));
    }
    let mut binds = Binds::default();
    let assignments: Vec<String> = columns
        .iter()
        .zip(values.iter())
        .map(|(column, value)| {
            let placeholder = binds.bind(value.clone());
            format!("{} = {placeholder}", quote(column))
        })
        .collect();
    let placeholders: Vec<BindValue> = rowids.iter().cloned().map(BindValue::Text).collect();
    let condition = crate::sql::in_list("ROWID", &placeholders, &mut |value| binds.bind(value));
    Ok(SqlQuery::plain(
        format!(
            "UPDATE {} SET {} WHERE {condition}",
            ident::qualified(schema, relation),
            assignments.join(", ")
        ),
        binds.values,
    ))
}

pub fn build_delete(schema: &str, relation: &str, rowids: &[String]) -> Result<SqlQuery, ApiError> {
    if rowids.is_empty() {
        return Err(ApiError::invalid_body("no rows to delete"));
    }
    let mut binds = Binds::default();
    let values: Vec<BindValue> = rowids.iter().cloned().map(BindValue::Text).collect();
    let condition = crate::sql::in_list("ROWID", &values, &mut |value| binds.bind(value));
    Ok(SqlQuery::plain(
        format!(
            "DELETE FROM {} WHERE {condition}",
            ident::qualified(schema, relation)
        ),
        binds.values,
    ))
}

fn render_columns(columns: &[String]) -> String {
    columns
        .iter()
        .map(|column| quote(column))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(columns: &[&str], values: Vec<BindValue>) -> InsertRow {
        InsertRow {
            columns: columns.iter().map(|column| column.to_string()).collect(),
            values,
            key: None,
        }
    }

    fn table_columns() -> Vec<String> {
        vec!["ID".to_string(), "TITLE".to_string()]
    }

    #[test]
    fn single_row_insert() {
        let rows = vec![row(
            &["ID", "TITLE"],
            vec![
                BindValue::Number("1".to_string()),
                BindValue::Text("a".to_string()),
            ],
        )];
        let built = build_insert("API", "TODOS", &table_columns(), &rows)
            .unwrap()
            .unwrap();
        assert_eq!(
            built.sql,
            "INSERT INTO \"API\".\"TODOS\" (\"ID\", \"TITLE\") VALUES (:1, :2)"
        );
        assert_eq!(built.binds.len(), 2);
    }

    #[test]
    fn an_empty_payload_object_inserts_the_column_defaults() {
        let rows = vec![row(&[], Vec::new())];
        let built = build_insert("API", "TODOS", &table_columns(), &rows)
            .unwrap()
            .unwrap();
        // `INSERT INTO t () VALUES ()` is not Oracle syntax, and `DEFAULT` is
        // the only way to let the database apply the column defaults.
        assert_eq!(
            built.sql,
            "INSERT INTO \"API\".\"TODOS\" (\"ID\", \"TITLE\") VALUES (DEFAULT, DEFAULT)"
        );
        assert!(built.binds.is_empty());
    }

    #[test]
    fn multi_row_inserts_use_insert_all() {
        let rows = vec![
            row(&["ID"], vec![BindValue::Number("1".to_string())]),
            row(
                &["ID", "TITLE"],
                vec![
                    BindValue::Number("2".to_string()),
                    BindValue::Text("b".to_string()),
                ],
            ),
        ];
        let built = build_insert("API", "TODOS", &table_columns(), &rows)
            .unwrap()
            .unwrap();
        assert_eq!(
            built.sql,
            "INSERT ALL INTO \"API\".\"TODOS\" (\"ID\") VALUES (:1) INTO \"API\".\"TODOS\" (\"ID\", \"TITLE\") VALUES (:2, :3) SELECT 1 FROM DUAL"
        );
        assert_eq!(built.binds.len(), 3);
    }

    #[test]
    fn empty_inserts_do_nothing() {
        assert!(
            build_insert("API", "TODOS", &table_columns(), &[])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn long_rowid_lists_are_chunked_below_the_in_limit() {
        let rowids: Vec<String> = (0..2500).map(|index| format!("ROWID{index}")).collect();
        let deleted = build_delete("API", "TODOS", &rowids).unwrap();
        assert_eq!(deleted.binds.len(), 2500);
        // Oracle rejects more than 1000 expressions per `IN` list (ORA-01795).
        assert_eq!(deleted.sql.matches("ROWID IN (").count(), 3);
        for chunk in deleted.sql.split("ROWID IN (").skip(1) {
            let list = chunk.split(')').next().unwrap_or_default();
            assert!(list.split(", ").count() <= 1000, "{list}");
        }

        let updated = build_update(
            "API",
            "TODOS",
            &["TITLE".to_string()],
            &[BindValue::Text("b".to_string())],
            &rowids[..1001],
        )
        .unwrap();
        assert_eq!(updated.sql.matches("ROWID IN (").count(), 2);
    }

    #[test]
    fn merge_can_update_and_insert() {
        let rows = vec![row(
            &["ID", "TITLE"],
            vec![
                BindValue::Number("1".to_string()),
                BindValue::Text("a".to_string()),
            ],
        )];
        let built = build_merge("API", "TODOS", &rows, &["ID".to_string()], true)
            .unwrap()
            .unwrap();
        assert_eq!(
            built.sql,
            "MERGE INTO \"API\".\"TODOS\" t USING (SELECT :1 AS \"ID\", :2 AS \"TITLE\" FROM DUAL) s ON (t.\"ID\" = s.\"ID\") WHEN MATCHED THEN UPDATE SET t.\"TITLE\" = s.\"TITLE\" WHEN NOT MATCHED THEN INSERT (\"ID\", \"TITLE\") VALUES (s.\"ID\", s.\"TITLE\")"
        );
        // The ON-clause column (`ID`) is never in UPDATE SET (ORA-38104).
        assert!(!built.sql.contains("SET t.\"ID\""), "{}", built.sql);
    }

    #[test]
    fn merge_binds_every_value_as_text_so_union_branches_share_a_type() {
        let rows = vec![
            row(
                &["ID", "AMOUNT"],
                vec![
                    BindValue::Number("1".to_string()),
                    BindValue::Number("10".to_string()),
                ],
            ),
            row(
                &["ID", "AMOUNT"],
                vec![
                    BindValue::Number("2".to_string()),
                    BindValue::Number("1.5".to_string()),
                ],
            ),
            row(
                &["ID", "AMOUNT"],
                vec![BindValue::Number("3".to_string()), BindValue::Null],
            ),
            row(
                &["ID", "AMOUNT"],
                vec![BindValue::Number("4".to_string()), BindValue::Bool(true)],
            ),
        ];
        let built = build_merge("API", "TODOS", &rows, &["ID".to_string()], true)
            .unwrap()
            .unwrap();
        assert!(
            built
                .binds
                .iter()
                .all(|bind| matches!(bind, BindValue::Text(_) | BindValue::Null)),
            "{:?}",
            built.binds
        );
        assert_eq!(built.binds[1], BindValue::Text("10".to_string()));
        assert_eq!(built.binds[3], BindValue::Text("1.5".to_string()));
        // A boolean keeps its numeric representation inside the text bind.
        assert_eq!(built.binds[7], BindValue::Text("1".to_string()));
    }

    #[test]
    fn ignore_duplicates_omits_the_matched_branch() {
        let rows = vec![row(&["ID"], vec![BindValue::Number("1".to_string())])];
        let built = build_merge("API", "TODOS", &rows, &["ID".to_string()], false)
            .unwrap()
            .unwrap();
        assert!(!built.sql.contains("WHEN MATCHED"));
        assert!(built.sql.contains("WHEN NOT MATCHED THEN INSERT"));
    }

    #[test]
    fn merge_requires_the_conflict_columns_in_every_row() {
        let rows = vec![row(&["TITLE"], vec![BindValue::Text("a".to_string())])];
        let err = build_merge("API", "TODOS", &rows, &["ID".to_string()], true).unwrap_err();
        assert_eq!(err.code, "PGRST102");
    }

    #[test]
    fn updates_and_deletes_are_restricted_to_rowids() {
        let updated = build_update(
            "API",
            "TODOS",
            &["TITLE".to_string()],
            &[BindValue::Text("b".to_string())],
            &["AAA".to_string(), "BBB".to_string()],
        )
        .unwrap();
        assert_eq!(
            updated.sql,
            "UPDATE \"API\".\"TODOS\" SET \"TITLE\" = :1 WHERE ROWID IN (:2, :3)"
        );
        assert_eq!(
            updated.binds,
            vec![
                BindValue::Text("b".to_string()),
                BindValue::Text("AAA".to_string()),
                BindValue::Text("BBB".to_string()),
            ]
        );

        let deleted = build_delete("API", "TODOS", &["AAA".to_string()]).unwrap();
        assert_eq!(
            deleted.sql,
            "DELETE FROM \"API\".\"TODOS\" WHERE ROWID IN (:1)"
        );
    }
}
