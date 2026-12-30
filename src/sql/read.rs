//! Renders a [`ReadPlan`] as an Oracle `SELECT` that returns one JSON document
//! per row.
//!
//! Shape:
//!
//! ```sql
//! SELECT JSON_OBJECT('ID' VALUE t."ID", 'NAME' VALUE t."NAME" RETURNING CLOB) AS "pgrst_json",
//!        COUNT(*) OVER () AS "pgrst_total"
//!   FROM "API"."TODOS" t
//!  WHERE t."ID" = :1
//!  ORDER BY t."ID" ASC NULLS FIRST
//!  OFFSET 10 ROWS FETCH NEXT 5 ROWS ONLY
//! ```
//!
//! Why JSON in the database: it keeps the driver interface tiny (one CLOB and
//! one number per row), lets Oracle apply its own ISO-8601 rendering for
//! date/time and its own NUMBER formatting, and mirrors PostgREST's
//! `json_agg(row_to_json(...))` architecture. The JSON documents are streamed
//! row by row and assembled into the final array by the response layer, so no
//! large intermediate buffer is needed.
//!
//! Embedded resources are correlated subqueries that return a JSON value:
//!
//! ```sql
//! 'project' VALUE JSON_QUERY((SELECT JSON_OBJECT('NAME' VALUE e1."NAME" RETURNING CLOB)
//!                               FROM "API"."PROJECTS" e1
//!                              WHERE e1."ID" = t."PROJECT_ID" AND ROWNUM = 1), '$')
//! ```
//!
//! Deviations from the PostgreSQL output of PostgREST, all forced by Oracle:
//! `JSON_OBJECT` instead of `row_to_json`, `COUNT(*) OVER ()` instead of a
//! window CTE, `REGEXP_LIKE` instead of `~`, `CONTAINS` instead of
//! `to_tsvector`, and `OFFSET/FETCH` instead of `LIMIT/OFFSET`.

use std::fmt::Write as _;

use crate::error::ApiError;
use crate::plan::{PlanColumn, ReadPlan, ResolvedFilter, ResolvedJoin, ResolvedLogicTree};
use crate::plan::{ResolvedLogicNode, ResolvedOrder};
use crate::query::{
    AggregateFunction, IsValue, JoinType, JsonOperand, JsonOperation, LogicOperator, OpExpr,
    Operation, OrderDirection, OrderNulls, QuantOperator, SimpleOperator,
};
use crate::schema::{Cardinality, Relationship};
use crate::sql::ident::{self, quote};
use crate::sql::{BindValue, JsonKind, RowAssembly, SqlQuery};

const ALIAS: &str = "t";
pub const JSON_COLUMN: &str = "pgrst_json";
pub const TOTAL_COLUMN: &str = "pgrst_total";

/// Extra predicate appended to the rendered statement.
enum Extra {
    /// Plain read: only the plan's own filters.
    None,
    /// `WHERE ROWID IN (...)`, used after a mutation identified its rows.
    Rowids(Vec<String>),
    /// Conditions that tie an embedded resource to its parent.
    Correlation(Vec<String>),
    /// `WHERE` clauses matching the primary key values of inserted rows.
    Keys {
        columns: Vec<String>,
        rows: Vec<Vec<BindValue>>,
    },
}

pub fn build_read(plan: &ReadPlan) -> Result<SqlQuery, ApiError> {
    let mut builder = Builder::default();
    let sql = builder.render(plan, ALIAS, &Extra::None)?;
    Ok(SqlQuery {
        sql,
        binds: builder.binds,
        assembly: builder.assembly,
    })
}

/// Reads the rows identified by `rowids` (PATCH/DELETE `return=representation`).
pub fn build_read_with_rowids(plan: &ReadPlan, rowids: &[String]) -> Result<SqlQuery, ApiError> {
    let mut builder = Builder::default();
    let sql = builder.render(plan, ALIAS, &Extra::Rowids(rowids.to_vec()))?;
    Ok(SqlQuery {
        sql,
        binds: builder.binds,
        assembly: builder.assembly,
    })
}

/// Reads back the rows an `INSERT` created, identified by their primary key.
pub fn build_read_with_keys(
    plan: &ReadPlan,
    columns: &[String],
    rows: Vec<Vec<BindValue>>,
) -> Result<SqlQuery, ApiError> {
    let mut builder = Builder::default();
    let sql = builder.render(
        plan,
        ALIAS,
        &Extra::Keys {
            columns: columns.to_vec(),
            rows,
        },
    )?;
    Ok(SqlQuery {
        sql,
        binds: builder.binds,
        assembly: builder.assembly,
    })
}

/// `SELECT ROWID ...` for the rows a mutation targets.
pub fn build_rowids(plan: &ReadPlan) -> Result<SqlQuery, ApiError> {
    let mut builder = Builder::default();
    let mut conditions = builder.conditions(plan, ALIAS, &Extra::None)?;
    if plan.range.limit == Some(0) {
        conditions.push("1 = 0".to_string());
    }
    let mut sql = format!(
        "SELECT ROWIDTOCHAR({ALIAS}.ROWID) AS {} FROM {} {ALIAS}",
        quote(JSON_COLUMN),
        ident::qualified(&plan.schema, &plan.relation)
    );
    if !conditions.is_empty() {
        let _ = write!(sql, " WHERE {}", conditions.join(" AND "));
    }
    append_order(&mut sql, plan, ALIAS)?;
    append_page(&mut sql, plan);
    Ok(SqlQuery::plain(sql, builder.binds))
}

fn append_order(sql: &mut String, plan: &ReadPlan, alias: &str) -> Result<(), ApiError> {
    if plan.order.is_empty() {
        return Ok(());
    }
    if plan.legacy && plan.order.iter().any(|term| !term.json_path.is_empty()) {
        return Err(legacy_needed("ordering by a JSON path"));
    }
    let terms: Vec<String> = plan
        .order
        .iter()
        .map(|term| order_term(term, alias))
        .collect();
    let _ = write!(sql, " ORDER BY {}", terms.join(", "));
    Ok(())
}

fn append_page(sql: &mut String, plan: &ReadPlan) {
    if plan.range.limit == Some(0) || (plan.range.offset == 0 && plan.range.limit.is_none()) {
        return;
    }
    if plan.legacy {
        // Pre-12.1 Oracle has no `OFFSET`/`FETCH`; number the ordered rows and
        // keep the window in a wrap. The extra `OREST_RN` column is trailing,
        // and the fetch path finds `pgrst_json` by name, so it is ignored.
        let mut numbered =
            format!("SELECT orest_i.*, ROWNUM AS \"OREST_RN\" FROM (\n{sql}\n) orest_i");
        if let Some(limit) = plan.range.limit {
            let _ = write!(
                numbered,
                " WHERE ROWNUM <= {}",
                plan.range.offset.saturating_add(limit)
            );
        }
        if plan.range.offset > 0 {
            sql.clear();
            let _ = write!(
                sql,
                "SELECT * FROM (\n{numbered}\n) WHERE \"OREST_RN\" > {}",
                plan.range.offset
            );
        } else {
            *sql = numbered;
        }
        return;
    }
    let _ = write!(sql, " OFFSET {} ROWS", plan.range.offset);
    if let Some(limit) = plan.range.limit {
        let _ = write!(sql, " FETCH NEXT {limit} ROWS ONLY");
    }
}

/// One `ORDER BY` term.
///
/// `alias` is the alias of the relation the term belongs to: an embedded
/// resource renders its own order inside its subquery, where the parent alias
/// (`t`) is out of scope.
fn order_term(term: &ResolvedOrder, alias: &str) -> String {
    let mut rendered = format!("{alias}.{}", quote(&term.column));
    if !term.json_path.is_empty() {
        // Oracle cannot order by the `CLOB` that `JSON_QUERY` returns, so a
        // JSON path in `order=` always sorts by the textual value.
        rendered = render_json_path_with(rendered, &term.json_path, true);
    }
    match term.direction {
        Some(OrderDirection::Asc) => rendered.push_str(" ASC"),
        Some(OrderDirection::Desc) => rendered.push_str(" DESC"),
        None => {}
    }
    match term.nulls {
        Some(OrderNulls::First) => rendered.push_str(" NULLS FIRST"),
        Some(OrderNulls::Last) => rendered.push_str(" NULLS LAST"),
        None => {}
    }
    rendered
}

#[derive(Default)]
struct Builder {
    binds: Vec<BindValue>,
    next_alias: usize,
    /// Set by the legacy projection: the plain output columns the fetch layer
    /// assembles into JSON documents.
    assembly: Option<RowAssembly>,
    /// Mirrors the current plan's `legacy` flag for the rendering helpers.
    legacy: bool,
}

impl Builder {
    fn bind(&mut self, value: BindValue) -> String {
        self.binds.push(value);
        format!(":{}", self.binds.len())
    }

    fn alias(&mut self, prefix: &str) -> String {
        self.next_alias += 1;
        format!("{prefix}{}", self.next_alias)
    }

    fn render(&mut self, plan: &ReadPlan, alias: &str, extra: &Extra) -> Result<String, ApiError> {
        self.legacy = plan.legacy;
        if plan.legacy {
            return self.render_legacy(plan, alias, extra);
        }
        let json = self.json_object(plan, alias)?;
        let mut sql = format!("SELECT {json} AS {}", quote(JSON_COLUMN));
        if plan.count.is_some() {
            let _ = write!(sql, ", COUNT(*) OVER () AS {}", quote(TOTAL_COLUMN));
        }
        let _ = write!(
            sql,
            " FROM {} {alias}",
            ident::qualified(&plan.schema, &plan.relation)
        );

        for join in &plan.joins {
            self.render_join(&mut sql, join, alias)?;
        }

        let group_by = self.group_by(plan, alias)?;
        let mut conditions = self.conditions(plan, alias, extra)?;
        if plan.range.limit == Some(0) {
            // Oracle rejects `FETCH NEXT 0 ROWS ONLY`, so an empty page is
            // expressed as an always-false predicate.
            conditions.push("1 = 0".to_string());
        }
        if !conditions.is_empty() {
            let _ = write!(sql, " WHERE {}", conditions.join(" AND "));
        }
        if let Some(group_by) = group_by {
            let _ = write!(sql, " GROUP BY {group_by}");
        }

        // Ordering a pure aggregate row makes no sense (and Oracle rejects it
        // when the column is neither grouped nor aggregated).
        if !is_aggregate_only(plan) {
            append_order(&mut sql, plan, alias)?;
        }
        if !matches!(extra, Extra::Rowids(_)) {
            append_page(&mut sql, plan);
        }
        Ok(sql)
    }

    /// The pre-12.2 projection: plain columns selected by name, with the JSON
    /// document assembled by the fetch layer (`SqlQuery::assembly`).
    fn render_legacy(
        &mut self,
        plan: &ReadPlan,
        alias: &str,
        extra: &Extra,
    ) -> Result<String, ApiError> {
        if !plan.embeds.is_empty() {
            return Err(legacy_needed("embedded resources"));
        }
        if !plan.joins.is_empty() {
            return Err(legacy_needed("a spread select over joined tables"));
        }
        let mut projections = Vec::with_capacity(plan.columns.len());
        let mut keys = Vec::with_capacity(plan.columns.len());
        for column in &plan.columns {
            let expr = self.column_expr(alias, column)?;
            keys.push((column.output_name.clone(), column_kind(column)));
            projections.push(format!("{expr} AS {}", quote(&column.output_name)));
        }
        if projections.is_empty() {
            return Err(ApiError::not_implemented("the select list is empty"));
        }
        let mut sql = format!("SELECT {}", projections.join(", "));
        if plan.count.is_some() {
            let _ = write!(sql, ", COUNT(*) OVER () AS {}", quote(TOTAL_COLUMN));
        }
        let _ = write!(
            sql,
            " FROM {} {alias}",
            ident::qualified(&plan.schema, &plan.relation)
        );

        let group_by = self.group_by(plan, alias)?;
        let mut conditions = self.conditions(plan, alias, extra)?;
        if plan.range.limit == Some(0) {
            conditions.push("1 = 0".to_string());
        }
        if !conditions.is_empty() {
            let _ = write!(sql, " WHERE {}", conditions.join(" AND "));
        }
        if let Some(group_by) = group_by {
            let _ = write!(sql, " GROUP BY {group_by}");
        }

        if !is_aggregate_only(plan) {
            append_order(&mut sql, plan, alias)?;
        }
        if !matches!(extra, Extra::Rowids(_)) {
            append_page(&mut sql, plan);
        }

        self.assembly = Some(RowAssembly {
            keys,
            total: plan.count.is_some(),
            nulls_stripped: plan.nulls_stripped,
        });
        Ok(sql)
    }

    fn render_join(
        &mut self,
        sql: &mut String,
        join: &ResolvedJoin,
        parent_alias: &str,
    ) -> Result<(), ApiError> {
        let keyword = match join.join_type {
            JoinType::Inner => "INNER JOIN",
            JoinType::Left => "LEFT JOIN",
        };
        let mut on = join_conditions(&join.relationship, parent_alias, &join.alias);
        for filter in &join.filters {
            on.push(self.filter(&join.alias, filter)?);
        }
        for tree in &join.logic {
            on.push(self.logic_tree(&join.alias, tree)?);
        }
        let _ = write!(
            sql,
            " {keyword} {} {} ON {}",
            ident::qualified(&join.schema, &join.relation),
            join.alias,
            on.join(" AND ")
        );
        Ok(())
    }

    fn json_object(&mut self, plan: &ReadPlan, alias: &str) -> Result<String, ApiError> {
        let mut pairs = Vec::with_capacity(plan.columns.len() + plan.embeds.len());
        for column in &plan.columns {
            let (expr, format_json) = self.column_expr_with_format(alias, column)?;
            pairs.push(format!(
                "'{}' VALUE {}{}",
                escape_key(&column.output_name),
                expr,
                if format_json { " FORMAT JSON" } else { "" }
            ));
        }
        for embed in &plan.embeds {
            let key = embed.key.clone().unwrap_or_else(|| embed.relation.clone());
            let value = self.embed_value(embed, alias)?;
            pairs.push(format!("'{}' VALUE {value}", escape_key(&key)));
        }
        if pairs.is_empty() {
            return Err(ApiError::not_implemented("the select list is empty"));
        }

        let mut json_object = format!("JSON_OBJECT({}", pairs.join(", "));
        if plan.nulls_stripped {
            json_object.push_str(" ABSENT ON NULL");
        }
        json_object.push_str(" RETURNING CLOB)");
        Ok(json_object)
    }

    /// A JSON value for one embedded resource.
    fn embed_value(&mut self, embed: &ReadPlan, parent_alias: &str) -> Result<String, ApiError> {
        let Some(relationship) = embed.relationship.as_ref() else {
            return Err(ApiError::not_implemented(
                "an embedded resource needs a foreign key relationship",
            ));
        };
        let child_alias = self.alias("e");
        let mut correlation = join_conditions(relationship, parent_alias, &child_alias);
        match embed.cardinality {
            Some(Cardinality::OneToMany) => {
                let sub = self.render(
                    embed,
                    &child_alias,
                    &Extra::Correlation(correlation.clone()),
                )?;
                let aggregate_alias = self.alias("a");
                // `pgrst_json` is a plain CLOB column of the inline view, not
                // a JSON generation function, so Oracle would quote it as a
                // string unless told `FORMAT JSON`. The outer `JSON_QUERY`
                // needs `RETURNING CLOB`: its default VARCHAR2(4000) silently
                // returns NULL for larger arrays.
                Ok(format!(
                    "JSON_QUERY(NVL((SELECT JSON_ARRAYAGG({aggregate_alias}.{} FORMAT JSON RETURNING CLOB) FROM ({sub}) {aggregate_alias}), TO_CLOB('[]')), '$' RETURNING CLOB)",
                    quote(JSON_COLUMN)
                ))
            }
            _ => {
                correlation.push("ROWNUM = 1".to_string());
                let sub = self.render(embed, &child_alias, &Extra::Correlation(correlation))?;
                // JSON_QUERY defaults to VARCHAR2(4000) and returns NULL when
                // the document is larger; RETURNING CLOB keeps the whole object.
                Ok(format!("JSON_QUERY(({sub}), '$' RETURNING CLOB)"))
            }
        }
    }

    fn group_by(&mut self, plan: &ReadPlan, alias: &str) -> Result<Option<String>, ApiError> {
        if !plan.columns.iter().any(|column| column.aggregate.is_some()) {
            return Ok(None);
        }
        let mut expressions = Vec::new();
        for column in &plan.columns {
            if column.aggregate.is_none() {
                expressions.push(self.column_expr(alias, column)?);
            }
        }
        if expressions.is_empty() {
            Ok(None)
        } else {
            Ok(Some(expressions.join(", ")))
        }
    }

    fn conditions(
        &mut self,
        plan: &ReadPlan,
        alias: &str,
        extra: &Extra,
    ) -> Result<Vec<String>, ApiError> {
        let mut conditions = Vec::new();
        for filter in &plan.filters {
            conditions.push(self.filter(alias, filter)?);
        }
        for tree in &plan.logic {
            conditions.push(self.logic_tree(alias, tree)?);
        }
        for embed in &plan.embeds {
            if embed.join_type == Some(JoinType::Inner) {
                conditions.push(self.embed_exists(embed, alias)?);
            }
        }
        match extra {
            Extra::None | Extra::Correlation(_) => {
                if let Extra::Correlation(correlation) = extra {
                    conditions.extend(correlation.iter().cloned());
                }
            }
            Extra::Rowids(rowids) => {
                if rowids.is_empty() {
                    conditions.push("1 = 0".to_string());
                } else {
                    let values: Vec<BindValue> =
                        rowids.iter().cloned().map(BindValue::Text).collect();
                    conditions.push(crate::sql::in_list(
                        &format!("{ALIAS}.ROWID"),
                        &values,
                        &mut |value| self.bind(value),
                    ));
                }
            }
            Extra::Keys { columns, rows } => {
                if rows.is_empty() || columns.is_empty() {
                    conditions.push("1 = 0".to_string());
                } else if columns.len() == 1 {
                    let values: Vec<BindValue> =
                        rows.iter().filter_map(|row| row.first().cloned()).collect();
                    conditions.push(crate::sql::in_list(
                        &format!("{ALIAS}.{}", quote(&columns[0])),
                        &values,
                        &mut |value| self.bind(value),
                    ));
                } else {
                    // Composite keys: one `AND` group per row, chunked so that no
                    // chunk exceeds Oracle's `IN`/expression limit.
                    let clauses: Vec<String> = rows
                        .chunks(crate::sql::MAX_IN_LIST)
                        .map(|chunk| {
                            let groups: Vec<String> = chunk
                                .iter()
                                .map(|row| {
                                    let parts: Vec<String> = columns
                                        .iter()
                                        .zip(row.iter())
                                        .map(|(column, value)| {
                                            let placeholder = self.bind(value.clone());
                                            format!("{ALIAS}.{} = {placeholder}", quote(column))
                                        })
                                        .collect();
                                    format!("({})", parts.join(" AND "))
                                })
                                .collect();
                            format!("({})", groups.join(" OR "))
                        })
                        .collect();
                    conditions.push(if clauses.len() == 1 {
                        clauses.into_iter().next().unwrap()
                    } else {
                        format!("({})", clauses.join(" OR "))
                    });
                }
            }
        }
        Ok(conditions)
    }

    /// `EXISTS (...)` for an `!inner` embed, which filters the parent rows.
    fn embed_exists(&mut self, embed: &ReadPlan, parent_alias: &str) -> Result<String, ApiError> {
        let Some(relationship) = embed.relationship.as_ref() else {
            return Err(ApiError::not_implemented(
                "an embedded resource needs a foreign key relationship",
            ));
        };
        let child_alias = self.alias("x");
        let mut conditions = join_conditions(relationship, parent_alias, &child_alias);
        for filter in &embed.filters {
            conditions.push(self.filter(&child_alias, filter)?);
        }
        for tree in &embed.logic {
            conditions.push(self.logic_tree(&child_alias, tree)?);
        }
        Ok(format!(
            "EXISTS (SELECT 1 FROM {} {child_alias} WHERE {})",
            ident::qualified(&embed.schema, &embed.relation),
            conditions.join(" AND ")
        ))
    }

    /// The SQL expression for one column, without the JSON key.
    fn column_expr(&mut self, alias: &str, column: &PlanColumn) -> Result<String, ApiError> {
        self.column_expr_with_format(alias, column)
            .map(|(expr, _)| expr)
    }

    /// The SQL expression of one column plus whether it is raw JSON text that
    /// the surrounding `JSON_OBJECT` has to embed with `FORMAT JSON`.
    fn column_expr_with_format(
        &mut self,
        alias: &str,
        column: &PlanColumn,
    ) -> Result<(String, bool), ApiError> {
        let from = column.from.as_deref().unwrap_or(alias);
        let is_star = column.column.as_deref().is_none_or(|name| name == "*");
        if column.aggregate == Some(AggregateFunction::Count) && is_star {
            return Ok(("COUNT(*)".to_string(), false));
        }
        let Some(name) = column.column.as_deref().filter(|name| *name != "*") else {
            return Err(ApiError::not_implemented(
                "a select item without a column is not supported",
            ));
        };

        let mut expr = format!("{from}.{}", quote(name));
        let mut format_json = false;
        if !column.json_path.is_empty() {
            if self.legacy {
                return Err(legacy_needed("a JSON path in the select list"));
            }
            // A cast or an aggregate needs a scalar, so the path is extracted
            // as text (`JSON_VALUE` returns VARCHAR2, which `CAST` accepts and
            // which aggregates can sort/compare). A bare `->` path keeps the
            // JSON value: it goes through `JSON_QUERY ... WITH WRAPPER` so
            // scalars do not turn into NULL, and is embedded with `FORMAT JSON`.
            let wants_text = column.cast.is_some()
                || column.aggregate.is_some()
                || column.aggregate_cast.is_some();
            expr = render_json_path_with(expr, &column.json_path, wants_text);
            format_json =
                !wants_text && matches!(column.json_path.last(), Some(JsonOperation::Arrow(_)));
        }
        if let Some(cast) = &column.cast {
            expr = format!("CAST({expr} AS {})", cast_type(cast)?);
        }
        if let Some(aggregate) = &column.aggregate {
            expr = format!("{}({expr})", aggregate_sql(aggregate));
        }
        if let Some(cast) = &column.aggregate_cast {
            expr = format!("CAST({expr} AS {})", cast_type(cast)?);
            format_json = false;
        }
        Ok((expr, format_json))
    }

    fn filter(&mut self, alias: &str, filter: &ResolvedFilter) -> Result<String, ApiError> {
        let column = self.target(alias, &filter.column, &filter.json_path)?;
        self.op_expr(&column, &filter.op)
    }

    /// A filter/order target: the quoted column plus its JSON path.
    ///
    /// Filtering and ordering always extract *text* (`JSON_VALUE`), because the
    /// `CLOB` that `JSON_QUERY` returns cannot be compared or sorted by Oracle.
    fn target(
        &self,
        alias: &str,
        column: &str,
        json_path: &[JsonOperation],
    ) -> Result<String, ApiError> {
        let expr = format!("{alias}.{}", quote(column));
        if json_path.is_empty() {
            return Ok(expr);
        }
        if self.legacy {
            return Err(legacy_needed("a JSON path in a filter"));
        }
        Ok(render_json_path_with(expr, json_path, true))
    }

    fn op_expr(&mut self, column: &str, op: &OpExpr) -> Result<String, ApiError> {
        let rendered = self.operation(column, op)?;
        Ok(if op.negate {
            format!("NOT ({rendered})")
        } else {
            rendered
        })
    }

    fn operation(&mut self, column: &str, op: &OpExpr) -> Result<String, ApiError> {
        match &op.op {
            // `neq` is plain `<>`; it compares scalars, so unlike the array and
            // range operators it can be rendered as is.
            Operation::Op(SimpleOperator::Neq, value) => {
                let placeholder = self.bind(BindValue::Text(value.clone()));
                Ok(format!("{column} <> {placeholder}"))
            }
            Operation::Op(operator, _value) => Err(ApiError::not_implemented(format!(
                "the '{operator:?}' operator needs array/range semantics, which Oracle does not provide natively"
            ))),
            Operation::OpQuant(operator, quantifier, value) => {
                if quantifier.is_some() {
                    return Err(ApiError::not_implemented(
                        "the any/all quantifiers need array semantics, which Oracle does not provide natively",
                    ));
                }
                let rendered = match operator {
                    QuantOperator::Eq => {
                        let placeholder = self.bind(BindValue::Text(value.clone()));
                        format!("{column} = {placeholder}")
                    }
                    QuantOperator::Gt => {
                        let placeholder = self.bind(BindValue::Text(value.clone()));
                        format!("{column} > {placeholder}")
                    }
                    QuantOperator::Gte => {
                        let placeholder = self.bind(BindValue::Text(value.clone()));
                        format!("{column} >= {placeholder}")
                    }
                    QuantOperator::Lt => {
                        let placeholder = self.bind(BindValue::Text(value.clone()));
                        format!("{column} < {placeholder}")
                    }
                    QuantOperator::Lte => {
                        let placeholder = self.bind(BindValue::Text(value.clone()));
                        format!("{column} <= {placeholder}")
                    }
                    QuantOperator::Like => {
                        let placeholder = self.bind(BindValue::Text(like_pattern(value)));
                        format!("{column} LIKE {placeholder}")
                    }
                    QuantOperator::ILike => {
                        let placeholder = self.bind(BindValue::Text(like_pattern(value)));
                        format!("LOWER({column}) LIKE LOWER({placeholder})")
                    }
                    QuantOperator::Match => {
                        let placeholder = self.bind(BindValue::Text(value.clone()));
                        format!("REGEXP_LIKE({column}, {placeholder})")
                    }
                    QuantOperator::IMatch => {
                        let placeholder = self.bind(BindValue::Text(value.clone()));
                        format!("REGEXP_LIKE({column}, {placeholder}, 'i')")
                    }
                };
                Ok(rendered)
            }
            Operation::In(values) => {
                if values.is_empty() {
                    // PostgREST compiles an empty list to `= ANY('{}')`, which
                    // is always false.
                    return Ok("1 = 0".to_string());
                }
                let values: Vec<BindValue> = values.iter().cloned().map(BindValue::Text).collect();
                // `in.(...)` lists can be longer than Oracle's 1000 expression
                // limit (ORA-01795), so they are chunked.
                Ok(crate::sql::in_list(column, &values, &mut |value| {
                    self.bind(value)
                }))
            }
            Operation::Is(value) => Ok(match value {
                IsValue::Null | IsValue::Unknown => format!("{column} IS NULL"),
                IsValue::NotNull => format!("{column} IS NOT NULL"),
                // Oracle has no boolean literals before 23ai; numeric flags are
                // the portable representation.
                IsValue::True => format!("{column} = 1"),
                IsValue::False => format!("{column} = 0"),
            }),
            Operation::IsDistinctFrom(value) => {
                // The driver binds one value per placeholder occurrence in a
                // SQL statement, so each of the three references gets its own
                // placeholder (repeating one `:1` would demand three values).
                let first = self.bind(BindValue::Text(value.clone()));
                let second = self.bind(BindValue::Text(value.clone()));
                let third = self.bind(BindValue::Text(value.clone()));
                Ok(format!(
                    "({column} != {first} OR ({column} IS NULL AND {second} IS NOT NULL) OR ({column} IS NOT NULL AND {third} IS NULL))"
                ))
            }
            Operation::Fts(_operator, language, value) => {
                if language.is_some() {
                    return Err(ApiError::not_implemented(
                        "full text search with an explicit language is not implemented yet",
                    ));
                }
                let placeholder = self.bind(BindValue::Text(value.clone()));
                Ok(format!("CONTAINS({column}, {placeholder}) > 0"))
            }
        }
    }

    fn logic_tree(&mut self, alias: &str, tree: &ResolvedLogicTree) -> Result<String, ApiError> {
        let mut parts = Vec::with_capacity(tree.children.len());
        for child in &tree.children {
            match child {
                ResolvedLogicNode::Leaf {
                    column,
                    json_path,
                    op,
                } => {
                    let column = self.target(alias, column, json_path)?;
                    parts.push(self.op_expr(&column, op)?);
                }
                ResolvedLogicNode::Tree(inner) => parts.push(self.logic_tree(alias, inner)?),
            }
        }
        let joiner = match tree.op {
            LogicOperator::And => " AND ",
            LogicOperator::Or => " OR ",
        };
        let expr = format!("({})", parts.join(joiner));
        Ok(if tree.negate {
            format!("NOT {expr}")
        } else {
            expr
        })
    }
}

fn is_aggregate_only(plan: &ReadPlan) -> bool {
    plan.columns.iter().any(|column| column.aggregate.is_some())
        && plan.columns.iter().all(|column| column.aggregate.is_some())
}

/// A clean 501 naming the feature that needs Oracle 12.2+ JSON support, so a
/// legacy server reports what is missing instead of an ORA-00904.
fn legacy_needed(feature: &str) -> ApiError {
    ApiError::not_implemented(format!("{feature} needs Oracle 12.2+ JSON support"))
}

/// Whether an assembled value is quoted: aggregates that produce numbers and
/// numeric columns stay bare, everything else is a string.
fn column_kind(column: &PlanColumn) -> JsonKind {
    if let Some(cast) = column.cast.as_deref().or(column.aggregate_cast.as_deref()) {
        return if is_numeric_cast(cast) {
            JsonKind::Number
        } else {
            JsonKind::Text
        };
    }
    match column.aggregate {
        Some(AggregateFunction::Count | AggregateFunction::Sum | AggregateFunction::Avg) => {
            JsonKind::Number
        }
        _ if column.numeric => JsonKind::Number,
        _ => JsonKind::Text,
    }
}

/// The `cast=` tokens that change a value into a JSON number (mirroring
/// [`cast_type`]'s `NUMBER` targets).
fn is_numeric_cast(cast: &str) -> bool {
    matches!(
        cast.trim().to_ascii_lowercase().as_str(),
        "int"
            | "int2"
            | "int4"
            | "int8"
            | "integer"
            | "smallint"
            | "bigint"
            | "numeric"
            | "decimal"
            | "real"
            | "float"
            | "float4"
            | "float8"
            | "double precision"
    )
}

fn aggregate_sql(function: &AggregateFunction) -> &'static str {
    match function {
        AggregateFunction::Sum => "SUM",
        AggregateFunction::Avg => "AVG",
        AggregateFunction::Count => "COUNT",
        AggregateFunction::Max => "MAX",
        AggregateFunction::Min => "MIN",
    }
}

/// Equality conditions tying a child resource to its parent. The relationship
/// is looked up from the parent, so `source_columns` live on the parent row
/// (rendered as `parent_alias`) and `target_columns` on the child.
fn join_conditions(
    relationship: &Relationship,
    parent_alias: &str,
    child_alias: &str,
) -> Vec<String> {
    relationship
        .source_columns
        .iter()
        .zip(relationship.target_columns.iter())
        .map(|(source, target)| {
            format!(
                "{child_alias}.{} = {parent_alias}.{}",
                quote(target),
                quote(source)
            )
        })
        .collect()
}

fn escape_key(key: &str) -> String {
    key.replace('\'', "''")
}

fn like_pattern(value: &str) -> String {
    // PostgREST accepts `*` as a wildcard for `like`/`ilike`.
    value.replace('*', "%")
}

fn cast_type(cast: &str) -> Result<String, ApiError> {
    let lowered = cast.trim().to_ascii_lowercase();
    let mapped = match lowered.as_str() {
        "int" | "int2" | "int4" | "int8" | "integer" | "smallint" | "bigint" | "numeric"
        | "decimal" | "real" | "float" | "float4" | "float8" | "double precision" => {
            "NUMBER".to_string()
        }
        "text" | "varchar" | "character varying" | "citext" | "name" => {
            "VARCHAR2(4000)".to_string()
        }
        "bool" | "boolean" => "NUMBER(1)".to_string(),
        "date" => "DATE".to_string(),
        "timestamp" | "timestamp without time zone" => "TIMESTAMP".to_string(),
        "timestamptz" | "timestamp with time zone" => "TIMESTAMP WITH TIME ZONE".to_string(),
        "json" | "jsonb" => "CLOB".to_string(),
        "bytea" => "BLOB".to_string(),
        other => ident::sanitize_type_name(other).ok_or_else(|| {
            ApiError::query_param(
                format!(
                    "failed to parse cast ({})",
                    crate::query::parser::echo(cast)
                ),
                "the cast type contains unsupported characters",
            )
        })?,
    };
    Ok(mapped)
}

/// Renders a JSON path over `expr`.
///
/// `JSON_VALUE` extracts a scalar as text, `JSON_QUERY` keeps a JSON value, so
/// the last operator decides which one is used - unless `force_text` is set,
/// which the comparison, sorting and cast contexts need.
///
/// In the select list both functions use `RETURNING CLOB`: without it they
/// default to `VARCHAR2(4000)` and silently return NULL for larger values.
/// In comparison/sorting contexts (`force_text`) the default type is kept
/// because Oracle cannot compare or sort CLOBs.
///
/// For a `->` path (`JSON_QUERY`) a scalar match is special: `JSON_QUERY`
/// without a wrapper returns NULL for scalars (with the default NULL ON
/// ERROR), which would turn `select=data->name` into `null` whenever `name` is
/// a string or number. The path is therefore queried `WITH WRAPPER` (so both
/// scalars and objects come back as `[...]`) and the outer brackets are
/// stripped; the caller embeds the result with `FORMAT JSON` in `JSON_OBJECT`.
fn render_json_path_with(expr: String, path: &[JsonOperation], force_text: bool) -> String {
    if path.is_empty() {
        return expr;
    }
    let mut json_path = String::from("$");
    for operation in path {
        let operand = match operation {
            JsonOperation::Arrow(operand) | JsonOperation::DoubleArrow(operand) => operand,
        };
        json_path.push_str(&operand_path(operand));
    }
    let json_path = json_path.replace('\'', "''");
    let as_text = matches!(path.last(), Some(JsonOperation::DoubleArrow(_)));
    if force_text {
        format!("JSON_VALUE({expr}, '{json_path}')")
    } else if as_text {
        format!("JSON_VALUE({expr}, '{json_path}' RETURNING CLOB)")
    } else {
        let wrapped = format!("JSON_QUERY({expr}, '{json_path}' RETURNING CLOB WITH WRAPPER)");
        format!("SUBSTR({wrapped}, 2, LENGTH({wrapped}) - 2)")
    }
}

fn operand_path(operand: &JsonOperand) -> String {
    match operand {
        JsonOperand::Key(key) => {
            let simple = key.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
                && key
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_alphabetic() || ch == '_');
            if simple {
                format!(".{key}")
            } else {
                format!(".\"{}\"", key.replace('"', "\\\""))
            }
        }
        JsonOperand::Index(index) if *index < 0 => {
            // `-1` is the last element; Oracle spells the n-th from the end as
            // `[last()-(n-1)]`.
            let from_end = index.unsigned_abs();
            if from_end == 1 {
                "[last()]".to_string()
            } else {
                format!("[last()-{}]", from_end - 1)
            }
        }

        JsonOperand::Index(index) => format!("[{index}]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::preferences::CountKind;
    use crate::api::range::RangeQuery;
    use crate::plan::{PlanColumn, ReadPlan, ResolvedFilter, ResolvedOrder};
    use crate::query::{OpExpr, QuantOperator, SimpleOperator};

    fn plan(columns: Vec<PlanColumn>) -> ReadPlan {
        ReadPlan {
            schema: "API".to_string(),
            relation: "TODOS".to_string(),
            key: None,
            cardinality: None,
            join_type: None,
            relationship: None,
            columns,
            joins: Vec::new(),
            embeds: Vec::new(),
            filters: Vec::new(),
            logic: Vec::new(),
            order: Vec::new(),
            range: RangeQuery::all(),
            count: None,
            nulls_stripped: false,
            legacy: false,
        }
    }

    fn column(name: &str) -> PlanColumn {
        PlanColumn {
            column: Some(name.to_string()),
            json_path: Vec::new(),
            cast: None,
            aggregate: None,
            aggregate_cast: None,
            from: None,
            output_name: name.to_string(),
            numeric: false,
        }
    }

    fn eq(value: &str) -> OpExpr {
        OpExpr {
            negate: false,
            op: Operation::OpQuant(QuantOperator::Eq, None, value.to_string()),
        }
    }

    fn relationship(cardinality: Cardinality) -> Relationship {
        Relationship {
            constraint_name: "FK_TODOS_PROJECT".to_string(),
            source_schema: "API".to_string(),
            source_table: "TODOS".to_string(),
            source_columns: vec!["PROJECT_ID".to_string()],
            target_schema: "API".to_string(),
            target_table: "PROJECTS".to_string(),
            target_columns: vec!["ID".to_string()],
            cardinality,
        }
    }

    fn embed(cardinality: Cardinality) -> ReadPlan {
        let mut child = plan(vec![column("NAME")]);
        child.key = Some("project".to_string());
        child.relation = "PROJECTS".to_string();
        child.cardinality = Some(cardinality);
        child.join_type = Some(JoinType::Left);
        child.relationship = Some(relationship(cardinality));
        child
    }

    #[test]
    fn renders_json_object_select() {
        let mut read = plan(vec![column("ID"), column("NAME")]);
        read.filters.push(ResolvedFilter {
            column: "ID".to_string(),
            json_path: Vec::new(),
            op: eq("1"),
        });
        read.order.push(ResolvedOrder {
            column: "ID".to_string(),
            json_path: Vec::new(),
            direction: Some(OrderDirection::Desc),
            nulls: Some(OrderNulls::First),
        });
        read.range = RangeQuery {
            offset: 10,
            limit: Some(5),
        };
        read.count = Some(CountKind::Exact);

        let built = build_read(&read).unwrap();
        assert_eq!(
            built.sql,
            "SELECT JSON_OBJECT('ID' VALUE t.\"ID\", 'NAME' VALUE t.\"NAME\" RETURNING CLOB) AS \"pgrst_json\", COUNT(*) OVER () AS \"pgrst_total\" FROM \"API\".\"TODOS\" t WHERE t.\"ID\" = :1 ORDER BY t.\"ID\" DESC NULLS FIRST OFFSET 10 ROWS FETCH NEXT 5 ROWS ONLY"
        );
        assert_eq!(built.binds, vec![BindValue::Text("1".to_string())]);
    }

    #[test]
    fn nulls_can_be_stripped() {
        let mut read = plan(vec![column("ID")]);
        read.nulls_stripped = true;
        let built = build_read(&read).unwrap();
        assert!(built.sql.contains("ABSENT ON NULL RETURNING CLOB"));
    }

    #[test]
    fn renders_in_list_and_empty_list() {
        let mut read = plan(vec![column("ID")]);
        read.filters.push(ResolvedFilter {
            column: "ID".to_string(),
            json_path: Vec::new(),
            op: OpExpr {
                negate: false,
                op: Operation::In(vec!["1".into(), "2".into()]),
            },
        });
        let built = build_read(&read).unwrap();
        assert!(built.sql.contains("t.\"ID\" IN (:1, :2)"));
        assert_eq!(built.binds.len(), 2);

        read.filters[0].op.op = Operation::In(vec![]);
        let built = build_read(&read).unwrap();
        assert!(built.sql.contains("WHERE 1 = 0"));
    }

    #[test]
    fn renders_null_checks_and_negation() {
        let mut read = plan(vec![column("ID")]);
        read.filters.push(ResolvedFilter {
            column: "NAME".to_string(),
            json_path: Vec::new(),
            op: OpExpr {
                negate: true,
                op: Operation::Is(IsValue::Null),
            },
        });
        let built = build_read(&read).unwrap();
        assert!(built.sql.contains("NOT (t.\"NAME\" IS NULL)"));
    }

    #[test]
    fn renders_like_with_star_wildcard() {
        let mut read = plan(vec![column("ID")]);
        read.filters.push(ResolvedFilter {
            column: "NAME".to_string(),
            json_path: Vec::new(),
            op: OpExpr {
                negate: false,
                op: Operation::OpQuant(QuantOperator::Like, None, "*ab*".to_string()),
            },
        });
        let built = build_read(&read).unwrap();
        assert!(built.sql.contains("t.\"NAME\" LIKE :1"));
        assert_eq!(built.binds, vec![BindValue::Text("%ab%".to_string())]);
    }

    #[test]
    fn renders_json_paths() {
        let read = plan(vec![PlanColumn {
            column: Some("DATA".to_string()),
            json_path: vec![
                JsonOperation::Arrow(JsonOperand::Key("a".into())),
                JsonOperation::DoubleArrow(JsonOperand::Key("b".into())),
            ],
            cast: None,
            aggregate: None,
            aggregate_cast: None,
            from: None,
            output_name: "b".to_string(),
            numeric: false,
        }]);
        let built = build_read(&read).unwrap();
        assert!(
            built
                .sql
                .contains("'b' VALUE JSON_VALUE(t.\"DATA\", '$.a.b' RETURNING CLOB)"),
            "{}",
            built.sql
        );
    }

    #[test]
    fn renders_json_value_paths_as_json() {
        let read = plan(vec![PlanColumn {
            column: Some("DATA".to_string()),
            json_path: vec![JsonOperation::Arrow(JsonOperand::Key("a".into()))],
            cast: None,
            aggregate: None,
            aggregate_cast: None,
            from: None,
            output_name: "a".to_string(),
            numeric: false,
        }]);
        let built = build_read(&read).unwrap();
        assert!(
            built.sql.contains(
                "'a' VALUE SUBSTR(JSON_QUERY(t.\"DATA\", '$.a' RETURNING CLOB WITH WRAPPER), 2, LENGTH(JSON_QUERY(t.\"DATA\", '$.a' RETURNING CLOB WITH WRAPPER)) - 2) FORMAT JSON"
            ),
            "{}",
            built.sql
        );
    }

    #[test]
    fn json_path_casts_extract_text_first() {
        let read = plan(vec![PlanColumn {
            column: Some("DATA".to_string()),
            json_path: vec![JsonOperation::DoubleArrow(JsonOperand::Key("age".into()))],
            cast: Some("int".to_string()),
            aggregate: None,
            aggregate_cast: None,
            from: None,
            output_name: "age".to_string(),
            numeric: false,
        }]);
        let built = build_read(&read).unwrap();
        assert!(
            built
                .sql
                .contains("'age' VALUE CAST(JSON_VALUE(t.\"DATA\", '$.age') AS NUMBER)"),
            "{}",
            built.sql
        );
        assert!(!built.sql.contains("FORMAT JSON"), "{}", built.sql);
    }

    #[test]
    fn renders_logic_trees() {
        let mut read = plan(vec![column("ID")]);
        read.logic.push(ResolvedLogicTree {
            negate: false,
            op: crate::query::LogicOperator::Or,
            children: vec![
                ResolvedLogicNode::Leaf {
                    column: "ID".to_string(),
                    json_path: Vec::new(),
                    op: eq("1"),
                },
                ResolvedLogicNode::Leaf {
                    column: "ID".to_string(),
                    json_path: Vec::new(),
                    op: eq("2"),
                },
            ],
        });
        let built = build_read(&read).unwrap();
        assert!(built.sql.contains("WHERE (t.\"ID\" = :1 OR t.\"ID\" = :2)"));
    }

    #[test]
    fn limit_zero_uses_always_false_predicate() {
        let mut read = plan(vec![column("ID")]);
        read.range = RangeQuery {
            offset: 0,
            limit: Some(0),
        };
        let built = build_read(&read).unwrap();
        assert!(built.sql.contains("WHERE 1 = 0"));
        assert!(!built.sql.contains("FETCH NEXT"));
    }

    #[test]
    fn array_operators_are_reported_as_not_implemented() {
        let mut read = plan(vec![column("ID")]);
        read.filters.push(ResolvedFilter {
            column: "TAGS".to_string(),
            json_path: Vec::new(),
            op: OpExpr {
                negate: false,
                op: Operation::Op(SimpleOperator::Contains, "a".to_string()),
            },
        });
        assert_eq!(build_read(&read).unwrap_err().code, "PGRST127");
    }

    #[test]
    fn ilike_uses_one_bind() {
        let mut read = plan(vec![column("ID")]);
        read.filters.push(ResolvedFilter {
            column: "NAME".to_string(),
            json_path: Vec::new(),
            op: OpExpr {
                negate: false,
                op: Operation::OpQuant(QuantOperator::ILike, None, "x".to_string()),
            },
        });
        let built = build_read(&read).unwrap();
        assert_eq!(built.binds.len(), 1);
        assert!(built.sql.contains("LOWER(t.\"NAME\") LIKE LOWER(:1)"));
    }

    #[test]
    fn renders_many_to_one_embeds_as_scalar_subqueries() {
        let mut read = plan(vec![column("ID")]);
        read.embeds.push(embed(Cardinality::ManyToOne));
        let built = build_read(&read).unwrap();
        assert!(
            built.sql.contains("'project' VALUE JSON_QUERY((SELECT JSON_OBJECT('NAME' VALUE e1.\"NAME\" RETURNING CLOB)"),
            "{}",
            built.sql
        );
        assert!(built.sql.contains("FROM \"API\".\"PROJECTS\" e1"));
        assert!(
            built
                .sql
                .contains("WHERE e1.\"ID\" = t.\"PROJECT_ID\" AND ROWNUM = 1")
        );
    }

    #[test]
    fn renders_one_to_many_embeds_as_json_arrays() {
        let mut read = plan(vec![column("ID")]);
        read.embeds.push(embed(Cardinality::OneToMany));
        let built = build_read(&read).unwrap();
        assert!(
            built
                .sql
                .contains("JSON_ARRAYAGG(a2.\"pgrst_json\" FORMAT JSON RETURNING CLOB)"),
            "{}",
            built.sql
        );
        assert!(built.sql.contains("TO_CLOB('[]')"), "{}", built.sql);
        assert!(built.sql.contains("WHERE e1.\"ID\" = t.\"PROJECT_ID\""));
        assert!(built.sql.contains("'$' RETURNING CLOB)"), "{}", built.sql);
    }

    #[test]
    fn inner_embeds_add_an_exists_predicate() {
        let mut read = plan(vec![column("ID")]);
        let mut child = embed(Cardinality::ManyToOne);
        child.join_type = Some(JoinType::Inner);
        child.filters.push(ResolvedFilter {
            column: "ID".to_string(),
            json_path: Vec::new(),
            op: eq("3"),
        });
        read.embeds.push(child);
        let built = build_read(&read).unwrap();
        assert!(
            built
                .sql
                .contains("EXISTS (SELECT 1 FROM \"API\".\"PROJECTS\""),
            "{}",
            built.sql
        );
        assert!(built.sql.contains("AND x2.\"ID\" = :2"), "{}", built.sql);
    }

    #[test]
    fn embeds_keep_their_own_order_and_page() {
        let mut read = plan(vec![column("ID")]);
        let mut child = embed(Cardinality::OneToMany);
        child.order.push(ResolvedOrder {
            column: "NAME".to_string(),
            json_path: Vec::new(),
            direction: Some(OrderDirection::Asc),
            nulls: None,
        });
        child.range = RangeQuery {
            offset: 0,
            limit: Some(2),
        };
        read.embeds.push(child);
        let built = build_read(&read).unwrap();
        // The order of an embedded resource is rendered inside its subquery,
        // where only the child alias is in scope.
        assert!(
            built.sql.contains("ORDER BY e1.\"NAME\" ASC"),
            "{}",
            built.sql
        );
        assert!(
            built.sql.contains("OFFSET 0 ROWS FETCH NEXT 2 ROWS ONLY"),
            "{}",
            built.sql
        );
    }

    #[test]
    fn legacy_servers_page_with_a_rownum_window() {
        let mut read = plan(vec![column("ID")]);
        read.legacy = true;
        read.order.push(ResolvedOrder {
            column: "ID".to_string(),
            json_path: Vec::new(),
            direction: Some(OrderDirection::Asc),
            nulls: None,
        });
        read.range = RangeQuery {
            offset: 10,
            limit: Some(5),
        };
        let built = build_read(&read).unwrap();
        assert!(!built.sql.contains("OFFSET"), "{}", built.sql);
        // The order stays inside the numbered window, so the page keeps it.
        assert!(built.sql.contains("ORDER BY t.\"ID\" ASC"), "{}", built.sql);
        assert!(
            built
                .sql
                .contains("SELECT orest_i.*, ROWNUM AS \"OREST_RN\" FROM ("),
            "{}",
            built.sql
        );
        assert!(built.sql.contains("WHERE ROWNUM <= 15"), "{}", built.sql);
        assert!(
            built.sql.contains("WHERE \"OREST_RN\" > 10"),
            "{}",
            built.sql
        );

        // An offset without a limit numbers every row and skips the first ones.
        let mut read = plan(vec![column("ID")]);
        read.legacy = true;
        read.range = RangeQuery {
            offset: 30,
            limit: None,
        };
        let built = build_read(&read).unwrap();
        assert!(!built.sql.contains("WHERE ROWNUM <="), "{}", built.sql);
        assert!(
            built.sql.contains("WHERE \"OREST_RN\" > 30"),
            "{}",
            built.sql
        );
    }

    #[test]
    fn legacy_servers_project_plain_columns_with_an_assembly() {
        let mut read = plan(vec![column("ID"), column("NAME")]);
        read.legacy = true;
        read.columns[0].numeric = true;
        read.count = Some(CountKind::Exact);
        let built = build_read(&read).unwrap();
        assert!(!built.sql.contains("JSON_OBJECT"), "{}", built.sql);
        assert!(
            built
                .sql
                .starts_with("SELECT t.\"ID\" AS \"ID\", t.\"NAME\" AS \"NAME\""),
            "{}",
            built.sql
        );
        assert!(
            built.sql.contains("COUNT(*) OVER () AS \"pgrst_total\""),
            "{}",
            built.sql
        );
        let assembly = built.assembly.expect("an assembly");
        assert_eq!(
            assembly.keys,
            vec![
                ("ID".to_string(), JsonKind::Number),
                ("NAME".to_string(), JsonKind::Text),
            ]
        );
        assert!(assembly.total);
    }

    #[test]
    fn legacy_servers_reject_the_json_only_features_with_pgrst127() {
        let mut read = plan(vec![column("ID")]);
        read.legacy = true;
        read.embeds.push(embed(Cardinality::OneToMany));
        assert_eq!(build_read(&read).unwrap_err().code, "PGRST127");

        let mut read = plan(vec![column("ID")]);
        read.legacy = true;
        read.filters.push(ResolvedFilter {
            column: "DATA".to_string(),
            json_path: vec![JsonOperation::DoubleArrow(JsonOperand::Key("name".into()))],
            op: eq("x"),
        });
        let error = build_read(&read).unwrap_err();
        assert_eq!(error.code, "PGRST127");
    }

    #[test]
    fn spread_columns_use_the_join_alias() {
        let mut read = plan(vec![column("ID")]);
        let mut spread = column("NAME");
        spread.from = Some("sp1".to_string());
        read.columns.push(spread);
        read.joins.push(ResolvedJoin {
            alias: "sp1".to_string(),
            schema: "API".to_string(),
            relation: "PROJECTS".to_string(),
            relationship: relationship(Cardinality::ManyToOne),
            join_type: JoinType::Left,
            filters: Vec::new(),
            logic: Vec::new(),
        });
        let built = build_read(&read).unwrap();
        assert!(
            built
                .sql
                .contains("LEFT JOIN \"API\".\"PROJECTS\" sp1 ON sp1.\"ID\" = t.\"PROJECT_ID\""),
            "{}",
            built.sql
        );
        assert!(built.sql.contains("'NAME' VALUE sp1.\"NAME\""));
    }

    #[test]
    fn aggregates_group_the_remaining_columns() {
        let read = plan(vec![
            column("PROJECT_ID"),
            PlanColumn {
                column: Some("ID".to_string()),
                json_path: Vec::new(),
                cast: None,
                aggregate: Some(AggregateFunction::Count),
                aggregate_cast: None,
                from: None,
                output_name: "total".to_string(),
                numeric: true,
            },
        ]);
        let built = build_read(&read).unwrap();
        assert!(
            built.sql.contains("'total' VALUE COUNT(t.\"ID\")"),
            "{}",
            built.sql
        );
        assert!(
            built.sql.contains("GROUP BY t.\"PROJECT_ID\""),
            "{}",
            built.sql
        );
        assert!(!built.sql.contains("GROUP BY t.\"PROJECT_ID\", t.\"ID\""));
    }

    #[test]
    fn count_star_and_aggregate_only_queries_skip_group_by_and_order() {
        let mut read = plan(vec![PlanColumn {
            column: None,
            json_path: Vec::new(),
            cast: None,
            aggregate: Some(AggregateFunction::Count),
            aggregate_cast: None,
            from: None,
            output_name: "count".to_string(),
            numeric: true,
        }]);
        read.order.push(ResolvedOrder {
            column: "ID".to_string(),
            json_path: Vec::new(),
            direction: None,
            nulls: None,
        });
        let built = build_read(&read).unwrap();
        assert!(
            built.sql.contains("'count' VALUE COUNT(*)"),
            "{}",
            built.sql
        );
        assert!(!built.sql.contains("GROUP BY"));
        assert!(!built.sql.contains("ORDER BY"));
    }

    #[test]
    fn filters_and_order_extract_json_paths_as_text() {
        let mut read = plan(vec![column("ID")]);
        read.filters.push(ResolvedFilter {
            column: "DATA".to_string(),
            json_path: vec![JsonOperation::DoubleArrow(JsonOperand::Key("name".into()))],
            op: eq("x"),
        });
        read.order.push(ResolvedOrder {
            column: "DATA".to_string(),
            json_path: vec![JsonOperation::Arrow(JsonOperand::Key("name".into()))],
            direction: Some(OrderDirection::Asc),
            nulls: None,
        });
        let built = build_read(&read).unwrap();
        assert!(
            built.sql.contains("JSON_VALUE(t.\"DATA\", '$.name') = :1"),
            "{}",
            built.sql
        );
        // 排序同样取文本：`JSON_QUERY` 返回的 CLOB 不能被 Oracle 比较。
        assert!(
            built
                .sql
                .contains("ORDER BY JSON_VALUE(t.\"DATA\", '$.name') ASC"),
            "{}",
            built.sql
        );
    }

    #[test]
    fn logic_tree_leaves_keep_their_json_path() {
        let mut read = plan(vec![column("ID")]);
        read.logic.push(ResolvedLogicTree {
            negate: false,
            op: crate::query::LogicOperator::Or,
            children: vec![ResolvedLogicNode::Leaf {
                column: "DATA".to_string(),
                json_path: vec![JsonOperation::DoubleArrow(JsonOperand::Key("name".into()))],
                op: eq("x"),
            }],
        });
        let built = build_read(&read).unwrap();
        assert!(
            built
                .sql
                .contains("(JSON_VALUE(t.\"DATA\", '$.name') = :1)"),
            "{}",
            built.sql
        );
    }

    #[test]
    fn negative_json_indexes_count_from_the_end() {
        assert_eq!(operand_path(&JsonOperand::Index(-1)), "[last()]");
        assert_eq!(operand_path(&JsonOperand::Index(-2)), "[last()-1]");
        assert_eq!(operand_path(&JsonOperand::Index(0)), "[0]");
    }

    #[test]
    fn neq_compiles_to_an_inequality() {
        let mut read = plan(vec![column("ID")]);
        read.filters.push(ResolvedFilter {
            column: "ID".to_string(),
            json_path: Vec::new(),
            op: OpExpr {
                negate: false,
                op: Operation::Op(SimpleOperator::Neq, "1".to_string()),
            },
        });
        let built = build_read(&read).unwrap();
        assert!(built.sql.contains("t.\"ID\" <> :1"), "{}", built.sql);
        assert_eq!(built.binds, vec![BindValue::Text("1".to_string())]);
    }

    #[test]
    fn is_distinct_from_uses_one_placeholder_per_occurrence() {
        let mut read = plan(vec![column("ID")]);
        read.filters.push(ResolvedFilter {
            column: "ID".to_string(),
            json_path: Vec::new(),
            op: OpExpr {
                negate: false,
                op: Operation::IsDistinctFrom("5".to_string()),
            },
        });
        let built = build_read(&read).unwrap();
        assert_eq!(built.binds.len(), 3, "{}", built.sql);
        assert!(built.sql.contains("t.\"ID\" != :1"), "{}", built.sql);
        assert!(built.sql.contains(":2 IS NOT NULL"), "{}", built.sql);
        assert!(built.sql.contains(":3 IS NULL"), "{}", built.sql);
    }

    #[test]
    fn primary_key_reads_are_chunked_below_the_in_limit() {
        let read = plan(vec![column("ID")]);
        let rows: Vec<Vec<BindValue>> = (0..1001)
            .map(|index| vec![BindValue::Number(index.to_string())])
            .collect();
        let built = build_read_with_keys(&read, &["ID".to_string()], rows).unwrap();
        assert_eq!(
            built.sql.matches("t.\"ID\" IN (").count(),
            2,
            "{}",
            built.sql
        );
        assert_eq!(built.binds.len(), 1001);
    }

    #[test]
    fn rowid_reads_use_a_text_column() {
        let mut read = plan(vec![column("ID")]);
        read.filters.push(ResolvedFilter {
            column: "ID".to_string(),
            json_path: Vec::new(),
            op: eq("1"),
        });
        read.range = RangeQuery {
            offset: 0,
            limit: Some(3),
        };
        let built = build_rowids(&read).unwrap();
        assert_eq!(
            built.sql,
            "SELECT ROWIDTOCHAR(t.ROWID) AS \"pgrst_json\" FROM \"API\".\"TODOS\" t WHERE t.\"ID\" = :1 OFFSET 0 ROWS FETCH NEXT 3 ROWS ONLY"
        );
    }

    #[test]
    fn reads_by_primary_key_cover_single_and_composite_keys() {
        let read = plan(vec![column("ID")]);
        let built = build_read_with_keys(
            &read,
            &["ID".to_string()],
            vec![vec![BindValue::Number("1".to_string())]],
        )
        .unwrap();
        assert!(
            built.sql.contains("WHERE t.\"ID\" IN (:1)"),
            "{}",
            built.sql
        );

        let built = build_read_with_keys(
            &read,
            &["ID".to_string(), "NAME".to_string()],
            vec![
                vec![
                    BindValue::Number("1".to_string()),
                    BindValue::Text("a".to_string()),
                ],
                vec![
                    BindValue::Number("2".to_string()),
                    BindValue::Text("b".to_string()),
                ],
            ],
        )
        .unwrap();
        assert!(
            built.sql.contains(
                "WHERE ((t.\"ID\" = :1 AND t.\"NAME\" = :2) OR (t.\"ID\" = :3 AND t.\"NAME\" = :4))"
            ),
            "{}",
            built.sql
        );
    }

    #[test]
    fn aggregate_queries_keep_window_counts() {
        let mut read = plan(vec![PlanColumn {
            column: Some("ID".to_string()),
            json_path: Vec::new(),
            cast: None,
            aggregate: Some(AggregateFunction::Max),
            aggregate_cast: None,
            from: None,
            output_name: "max".to_string(),
            numeric: true,
        }]);
        read.count = Some(CountKind::Exact);
        let built = build_read(&read).unwrap();
        assert!(
            built.sql.contains("'max' VALUE MAX(t.\"ID\")"),
            "{}",
            built.sql
        );
        assert!(built.sql.contains("COUNT(*) OVER ()"), "{}", built.sql);
    }
}
