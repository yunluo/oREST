//! Oracle data dictionary queries used to build the schema cache.
//!
//! These are the Oracle counterparts of PostgREST's `pg_catalog` queries in
//! `Catalog/Query.hs`. Every query returns one JSON document per row (column
//! `pgrst_json`), exactly like the read path, so the loader only has to deal
//! with JSON instead of driver specific row types.
//!
//! The exposed schema names are bound as `:1`, `:2`, ... (see
//! [`schema_bind_list`]), never interpolated into the SQL text.

use crate::sql::{BindValue, SqlQuery};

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

pub fn queries(schemas: &[String]) -> CatalogQueries {
    CatalogQueries {
        relations: relations(schemas),
        columns: columns(schemas),
        primary_keys: primary_keys(schemas),
        unique_constraints: unique_constraints(schemas),
        foreign_keys: foreign_keys(schemas),
        routines: routines(schemas),
        routine_signatures: routine_signatures(schemas),
    }
}

/// Wraps a data dictionary query so that every row is returned as a JSON
/// document. `columns` are the output column names of `inner`, which have to be
/// spelled exactly as Oracle returns them (unquoted aliases fold to uppercase).
fn wrap(inner: &str, columns: &[&str], schemas: &[String]) -> SqlQuery {
    let pairs: Vec<String> = columns
        .iter()
        .map(|column| format!("'{column}' VALUE t.\"{column}\""))
        .collect();
    let sql = format!(
        "SELECT JSON_OBJECT({} RETURNING CLOB) AS \"pgrst_json\"\n  FROM (\n{}\n) t",
        pairs.join(", "),
        inner.replace("{schemas}", &schema_bind_list(schemas.len()))
    );
    SqlQuery {
        sql,
        binds: schemas
            .iter()
            .map(|schema| BindValue::Text(schema.clone()))
            .collect(),
    }
}

/// Tables, views and materialized views in the exposed schemas.
fn relations(schemas: &[String]) -> SqlQuery {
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
        schemas,
    )
}

/// Columns with the information needed for JSON conversion and coercion.
fn columns(schemas: &[String]) -> SqlQuery {
    wrap(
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
          c.hidden_column
     FROM all_tab_columns c
    WHERE c.owner IN ({schemas})
      AND c.hidden_column = 'NO'
    ORDER BY c.owner, c.table_name, c.column_id",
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
        ],
        schemas,
    )
}

/// Primary keys, one row per key column, ordered by position.
fn primary_keys(schemas: &[String]) -> SqlQuery {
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
        schemas,
    )
}

/// Unique constraints, used to detect one-to-one relationships.
fn unique_constraints(schemas: &[String]) -> SqlQuery {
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
        schemas,
    )
}

/// Foreign keys; the join on the target constraints gives the referenced
/// columns in the same positional order, which is what resource embedding
/// needs.
fn foreign_keys(schemas: &[String]) -> SqlQuery {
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
        schemas,
    )
}

/// Routines exposed as `/rpc/*`: standalone and packaged functions and
/// procedures with their `IN`/`OUT` arguments. `POSITION = 0` carries the
/// return type of a function.
fn routines(schemas: &[String]) -> SqlQuery {
    wrap(
        "\
   SELECT a.owner,
          a.object_name,
          a.package_name,
          a.procedure_name,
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
    ORDER BY a.owner, a.object_name, a.package_name, a.procedure_name,
             a.overload, a.sequence",
        &[
            "OWNER",
            "OBJECT_NAME",
            "PACKAGE_NAME",
            "PROCEDURE_NAME",
            "ARGUMENT_NAME",
            "POSITION",
            "SEQUENCE",
            "DATA_TYPE",
            "IN_OUT",
            "OVERLOAD",
        ],
        schemas,
    )
}

/// Whether a routine is a function or a procedure. `ALL_ARGUMENTS` alone cannot
/// tell them apart reliably (a procedure may have no `OUT` argument).
fn routine_signatures(schemas: &[String]) -> SqlQuery {
    wrap(
        "\
   SELECT p.owner, p.object_name, p.package_name, p.procedure_name, p.object_type
     FROM all_procedures p
    WHERE p.owner IN ({schemas})
      AND p.object_type IN ('FUNCTION', 'PROCEDURE')
    ORDER BY p.owner, p.object_name, p.package_name, p.procedure_name",
        &[
            "OWNER",
            "OBJECT_NAME",
            "PACKAGE_NAME",
            "PROCEDURE_NAME",
            "OBJECT_TYPE",
        ],
        schemas,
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
        for (label, query) in queries(&schemas).labelled() {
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
            assert_eq!(query.binds.len(), 2, "{label} binds");
        }
    }
}
