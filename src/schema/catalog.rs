//! Oracle data dictionary queries used to build the schema cache.
//!
//! These are the Oracle counterparts of PostgREST's `pg_catalog` queries in
//! `Catalog/Query.hs`. Every query returns one JSON document per row (column
//! `pgrst_json`), exactly like the read path, so the loader only has to deal
//! with JSON instead of driver specific row types.
//!
//! The exposed schema names are bound as `:1`, `:2`, ... (see
//! [`schema_bind_list`]), never interpolated into the SQL text.

use crate::sql::{BindValue, JsonKind, RowAssembly, SqlQuery};

/// Produces `:1, :2, ...` for `n` bind variables.
pub fn schema_bind_list(n: usize) -> String {
    (1..=n)
        .map(|index| format!(":{index}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The data dictionary queries needed for one schema cache load.
#[derive(Debug, Clone)]
pub struct CatalogQueries {
    pub relations: SqlQuery,
    pub columns: SqlQuery,
    pub primary_keys: SqlQuery,
    pub unique_constraints: SqlQuery,
    pub foreign_keys: SqlQuery,
    pub routines: SqlQuery,
    pub routine_signatures: SqlQuery,
}

impl CatalogQueries {
    /// All queries in load order, with a label used in error messages.
    pub fn labelled(&self) -> [(&'static str, &SqlQuery); 7] {
        [
            ("relations", &self.relations),
            ("columns", &self.columns),
            ("primary keys", &self.primary_keys),
            ("unique constraints", &self.unique_constraints),
            ("foreign keys", &self.foreign_keys),
            ("routines", &self.routines),
            ("routine signatures", &self.routine_signatures),
        ]
    }
}

pub fn queries(schemas: &[String], legacy: bool, has_virtual_columns: bool) -> CatalogQueries {
    CatalogQueries {
        relations: relations(schemas, legacy),
        columns: columns(schemas, legacy, has_virtual_columns),
        primary_keys: primary_keys(schemas, legacy),
        unique_constraints: unique_constraints(schemas, legacy),
        foreign_keys: foreign_keys(schemas, legacy),
        routines: routines(schemas, legacy),
        routine_signatures: routine_signatures(schemas, legacy),
    }
}

/// Server version probes, tried in order. `v$version` needs a grant that
/// application accounts often lack, while `product_component_version` is
/// readable by PUBLIC. The value is aliased to `pgrst_json` because the fetch
/// path keys rows by that column name; the string itself is the raw banner or
/// version, not JSON, and [`crate::schema::load::parse_version`] consumes it.
pub fn version_probes() -> [SqlQuery; 2] {
    [
        SqlQuery::plain(
            "SELECT banner AS \"pgrst_json\" FROM v$version WHERE ROWNUM = 1",
            Vec::new(),
        ),
        SqlQuery::plain(
            "SELECT version AS \"pgrst_json\" FROM product_component_version WHERE ROWNUM = 1",
            Vec::new(),
        ),
    ]
}

/// Wraps a data dictionary query so that every row is returned as a JSON
/// document. `columns` are the output column names of `inner`, which have to be
/// spelled exactly as Oracle returns them (unquoted aliases fold to uppercase).
///
/// On a server without `JSON_OBJECT` (Oracle < 12.2) the columns are selected
/// plainly and [`SqlQuery::assembly`] tells the fetch layer how to build the
/// document. `numbers` names the columns that must not be quoted.
fn wrap(
    inner: &str,
    columns: &[&str],
    numbers: &[&str],
    schemas: &[String],
    legacy: bool,
) -> SqlQuery {
    // The driver requires one bind value per placeholder *occurrence* in a
    // SQL statement (unlike PL/SQL, where a repeated name shares one bind).
    // Queries such as `relations` use `{schemas}` in several subqueries, so
    // every occurrence gets fresh positional placeholders and its own copy
    // of the schema values instead of repeating `:1`.
    let mut binds: Vec<BindValue> = Vec::new();
    let mut body = String::with_capacity(inner.len());
    let mut rest = inner;
    while let Some(position) = rest.find("{schemas}") {
        body.push_str(&rest[..position]);
        let placeholders: Vec<String> = schemas
            .iter()
            .map(|schema| {
                binds.push(BindValue::Text(schema.clone()));
                format!(":{}", binds.len())
            })
            .collect();
        body.push_str(&placeholders.join(", "));
        rest = &rest[position + "{schemas}".len()..];
    }
    body.push_str(rest);
    if !legacy {
        let pairs: Vec<String> = columns
            .iter()
            .map(|column| format!("'{column}' VALUE t.\"{column}\""))
            .collect();
        let sql = format!(
            "SELECT JSON_OBJECT({} RETURNING CLOB) AS \"pgrst_json\"\n  FROM (\n{}\n) t",
            pairs.join(", "),
            body
        );
        return SqlQuery::plain(sql, binds);
    }
    let projection: Vec<String> = columns
        .iter()
        .map(|column| format!("t.\"{column}\""))
        .collect();
    let sql = format!("SELECT {}\n  FROM (\n{}\n) t", projection.join(", "), body);
    let keys = columns
        .iter()
        .map(|column| {
            let kind = if numbers.contains(column) {
                JsonKind::Number
            } else {
                JsonKind::Text
            };
            (column.to_string(), kind)
        })
        .collect();
    SqlQuery {
        sql,
        binds,
        assembly: Some(RowAssembly {
            keys,
            total: false,
            nulls_stripped: false,
        }),
    }
}

/// Tables, views and materialized views in the exposed schemas.
fn relations(schemas: &[String], legacy: bool) -> SqlQuery {
    wrap(
        "\
   SELECT t.owner, t.table_name, 'TABLE' AS relkind
     FROM all_tables t
    WHERE t.owner IN ({schemas})
      AND t.secondary = 'N'
      AND t.dropped = 'NO'
      AND t.table_name NOT LIKE 'BIN$%'
   UNION ALL
   SELECT v.owner, v.view_name AS table_name, 'VIEW' AS relkind
     FROM all_views v
    WHERE v.owner IN ({schemas})
   UNION ALL
   SELECT m.owner, m.mview_name AS table_name, 'MATERIALIZED VIEW' AS relkind
     FROM all_mviews m
    WHERE m.owner IN ({schemas})
   ORDER BY 1, 2",
        &["OWNER", "TABLE_NAME", "RELKIND"],
        &[],
        schemas,
        legacy,
    )
}

/// Columns with the information needed for JSON conversion and coercion.
/// `ALL_TAB_COLUMNS` never carries `HIDDEN_COLUMN` (it filters hidden columns
/// out); `ALL_TAB_COLS` has the column since Oracle 10g, so it is used for
/// every server version. `VIRTUAL_COLUMN` only exists from 11g on (10g has no
/// virtual columns), so older servers select a literal `'NO'` instead.
fn columns(schemas: &[String], legacy: bool, has_virtual_columns: bool) -> SqlQuery {
    let virtual_expr = if has_virtual_columns {
        "c.virtual_column"
    } else {
        "'NO' AS virtual_column"
    };
    let inner = format!(
        "\
   SELECT c.owner,
          c.table_name,
          c.column_name,
          c.data_type,
          c.data_precision,
          c.data_scale,
          c.char_length,
          c.nullable,
          c.column_id,
          c.hidden_column,
          {virtual_expr}
     FROM all_tab_cols c
    WHERE c.owner IN ({{schemas}})
      AND c.hidden_column = 'NO'
    ORDER BY c.owner, c.table_name, c.column_id"
    );
    wrap(
        &inner,
        &[
            "OWNER",
            "TABLE_NAME",
            "COLUMN_NAME",
            "DATA_TYPE",
            "DATA_PRECISION",
            "DATA_SCALE",
            "CHAR_LENGTH",
            "NULLABLE",
            "COLUMN_ID",
            "HIDDEN_COLUMN",
            "VIRTUAL_COLUMN",
        ],
        &["DATA_PRECISION", "DATA_SCALE", "CHAR_LENGTH", "COLUMN_ID"],
        schemas,
        legacy,
    )
}

/// Primary keys, one row per key column, ordered by position.
fn primary_keys(schemas: &[String], legacy: bool) -> SqlQuery {
    wrap(
        "\
   SELECT c.owner, c.table_name, cc.column_name, cc.position
     FROM all_constraints c
     JOIN all_cons_columns cc
       ON cc.owner = c.owner
      AND cc.constraint_name = c.constraint_name
    WHERE c.constraint_type = 'P'
      AND c.owner IN ({schemas})
    ORDER BY c.owner, c.table_name, cc.position",
        &["OWNER", "TABLE_NAME", "COLUMN_NAME", "POSITION"],
        &["POSITION"],
        schemas,
        legacy,
    )
}

/// Unique constraints, used to detect one-to-one relationships.
fn unique_constraints(schemas: &[String], legacy: bool) -> SqlQuery {
    wrap(
        "\
   SELECT c.owner, c.table_name, c.constraint_name, cc.column_name, cc.position
     FROM all_constraints c
     JOIN all_cons_columns cc
       ON cc.owner = c.owner
      AND cc.constraint_name = c.constraint_name
    WHERE c.constraint_type = 'U'
      AND c.owner IN ({schemas})
    ORDER BY c.owner, c.table_name, c.constraint_name, cc.position",
        &[
            "OWNER",
            "TABLE_NAME",
            "CONSTRAINT_NAME",
            "COLUMN_NAME",
            "POSITION",
        ],
        &["POSITION"],
        schemas,
        legacy,
    )
}

/// Foreign keys; the join on the target constraints gives the referenced
/// columns in the same positional order, which is what resource embedding
/// needs.
fn foreign_keys(schemas: &[String], legacy: bool) -> SqlQuery {
    wrap(
        "\
   SELECT c.owner            AS source_schema,
          c.table_name       AS source_table,
          c.constraint_name  AS constraint_name,
          cc.column_name     AS source_column,
          cc.position        AS position,
          r.owner            AS target_schema,
          r.table_name       AS target_table,
          rcc.column_name    AS target_column
     FROM all_constraints c
     JOIN all_cons_columns cc
       ON cc.owner = c.owner
      AND cc.constraint_name = c.constraint_name
     JOIN all_constraints r
       ON r.owner = c.r_owner
      AND r.constraint_name = c.r_constraint_name
     JOIN all_cons_columns rcc
       ON rcc.owner = r.owner
      AND rcc.constraint_name = r.constraint_name
      AND rcc.position = cc.position
    WHERE c.constraint_type = 'R'
      AND c.owner IN ({schemas})
    ORDER BY c.owner, c.table_name, c.constraint_name, cc.position",
        &[
            "SOURCE_SCHEMA",
            "SOURCE_TABLE",
            "CONSTRAINT_NAME",
            "SOURCE_COLUMN",
            "POSITION",
            "TARGET_SCHEMA",
            "TARGET_TABLE",
            "TARGET_COLUMN",
        ],
        &["POSITION"],
        schemas,
        legacy,
    )
}

/// Routines exposed as `/rpc/*`: standalone and packaged functions and
/// procedures with their `IN`/`OUT` arguments. `POSITION = 0` carries the
/// return type of a function. `ALL_ARGUMENTS` has no `PROCEDURE_NAME` column:
/// `OBJECT_NAME` is the subprogram name and `PACKAGE_NAME` the package it
/// belongs to (empty for standalone routines).
fn routines(schemas: &[String], legacy: bool) -> SqlQuery {
    wrap(
        "\
   SELECT a.owner,
          a.object_name,
          a.package_name,
          a.argument_name,
          a.position,
          a.sequence,
          a.data_type,
          a.in_out,
          a.overload
     FROM all_arguments a
    WHERE a.owner IN ({schemas})
      AND a.data_level = 0
      AND a.object_name NOT LIKE 'BIN$%'
    ORDER BY a.owner, a.object_name, a.package_name,
             a.overload, a.sequence",
        &[
            "OWNER",
            "OBJECT_NAME",
            "PACKAGE_NAME",
            "ARGUMENT_NAME",
            "POSITION",
            "SEQUENCE",
            "DATA_TYPE",
            "IN_OUT",
            "OVERLOAD",
        ],
        &["POSITION", "SEQUENCE"],
        schemas,
        legacy,
    )
}

/// Every declared function/procedure, used to pick up zero-argument
/// procedures that `ALL_ARGUMENTS` omits starting with Oracle 12.1.0.2.
/// `ALL_PROCEDURES` has no `PACKAGE_NAME` column: for a packaged subprogram
/// `OBJECT_NAME` is the package name and `PROCEDURE_NAME` the subprogram name;
/// for a standalone routine `PROCEDURE_NAME` repeats `OBJECT_NAME` (or is
/// null). `OBJECT_TYPE` distinguishes functions from procedures.
fn routine_signatures(schemas: &[String], legacy: bool) -> SqlQuery {
    wrap(
        "\
   SELECT p.owner, p.object_name, p.procedure_name, p.object_type
     FROM all_procedures p
    WHERE p.owner IN ({schemas})
      AND p.object_type IN ('FUNCTION', 'PROCEDURE')
    ORDER BY p.owner, p.object_name, p.procedure_name",
        &["OWNER", "OBJECT_NAME", "PROCEDURE_NAME", "OBJECT_TYPE"],
        &[],
        schemas,
        legacy,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_list_is_positional() {
        assert_eq!(schema_bind_list(3), ":1, :2, :3");
    }

    #[test]
    fn every_query_returns_json_and_binds_its_schemas() {
        let schemas = vec!["API".to_string(), "OTHER".to_string()];
        for (label, query) in queries(&schemas, false, true).labelled() {
            assert!(
                query.sql.starts_with("SELECT JSON_OBJECT("),
                "{label} does not return JSON"
            );
            assert!(
                query.sql.contains("AS \"pgrst_json\""),
                "{label} is missing the pgrst_json alias"
            );
            assert!(
                !query.sql.contains("{schemas}"),
                "{label} still contains the placeholder"
            );
            assert!(
                query.sql.contains(":1"),
                "{label} does not bind its schemas"
            );
            // The driver needs one value per placeholder occurrence, so each
            // placeholder must appear exactly once and have one bind.
            assert!(query.binds.len() >= 2, "{label} binds");
            for index in 1..=query.binds.len() {
                let placeholder = format!(":{index}");
                assert_eq!(
                    query.sql.matches(&placeholder).count(),
                    1,
                    "{label} placeholder {placeholder} must occur once"
                );
            }
            assert!(query.assembly.is_none(), "{label} carries an assembly");
        }
        // `relations` uses `{schemas}` in three subqueries: two schemas need
        // six values, not two shared placeholders.
        let relations = queries(&schemas, false, true).relations;
        assert_eq!(relations.binds.len(), 6);
        // The single-schema case (the one that failed at startup) must work
        // the same way: three occurrences, three values.
        let relations = queries(&["API".to_string()], false, true).relations;
        assert_eq!(relations.binds.len(), 3);
        for index in 1..=3 {
            assert_eq!(
                relations.sql.matches(&format!(":{index}")).count(),
                1,
                "{}",
                relations.sql
            );
        }
    }

    #[test]
    fn legacy_queries_select_plain_columns_with_an_assembly() {
        let schemas = vec!["API".to_string()];
        for (label, query) in queries(&schemas, true, true).labelled() {
            assert!(
                !query.sql.contains("JSON_OBJECT"),
                "{label} still uses JSON_OBJECT"
            );
            let assembly = query.assembly.as_ref().unwrap_or_else(|| {
                panic!("{label} does not carry a row assembly");
            });
            assert!(!assembly.keys.is_empty(), "{label} has no keys");
            assert!(!assembly.total, "{label} should not have a total");
            assert!(
                query.sql.contains(":1"),
                "{label} does not bind its schemas"
            );
        }
        // Numbers are declared so they are not quoted in the JSON document.
        let binding = queries(&schemas, true, true).primary_keys.assembly.unwrap();
        let position = binding
            .keys
            .iter()
            .find(|(key, _)| key == "POSITION")
            .unwrap();
        assert_eq!(position.1, JsonKind::Number);
        // The legacy column dictionary reads ALL_TAB_COLS.
        assert!(
            queries(&schemas, true, true)
                .columns
                .sql
                .contains("FROM all_tab_cols c"),
            "{}",
            queries(&schemas, true, true).columns.sql
        );
        // 10g has no VIRTUAL_COLUMN dictionary column; a literal is selected
        // instead so the query stays runnable there.
        let columns_10g = queries(&schemas, true, false).columns.sql;
        assert!(
            columns_10g.contains("'NO' AS virtual_column"),
            "{columns_10g}"
        );
        assert!(!columns_10g.contains("c.virtual_column"), "{columns_10g}");
        assert!(
            queries(&schemas, false, true)
                .columns
                .sql
                .contains("c.virtual_column"),
            "{}",
            queries(&schemas, false, true).columns.sql
        );
    }
}
