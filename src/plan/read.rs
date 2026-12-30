//! Read (GET/HEAD) plans.
//!
//! A `ReadPlan` is what PostgREST calls a `ReadPlan`: identifiers are already
//! resolved to their data dictionary spelling, so the SQL builder only has to
//! render. Embedded resources (`select=client(*)`) are recursive
//! `ReadPlan`s carrying the relationship that joins them to their parent, and
//! spread embeds (`select=...client(*)`) become a join on the parent row with
//! the child columns flattened into the same JSON object.

use crate::api::preferences::CountKind;
use crate::api::range::RangeQuery;
use crate::error::ApiError;
use crate::query::{
    AggregateFunction, EmbedPath, JoinType, JsonOperation, LogicNode, LogicTree, OpExpr,
    OrderDirection, OrderNulls, SelectItem,
};
use crate::schema::{Cardinality, Column, ColumnType, Relation, Relationship, SchemaCache};

#[derive(Debug, Clone)]
pub struct PlanColumn {
    /// Resolved column name, `None` for `count()`.
    pub column: Option<String>,
    pub json_path: Vec<JsonOperation>,
    pub cast: Option<String>,
    pub aggregate: Option<AggregateFunction>,
    pub aggregate_cast: Option<String>,
    /// SQL alias of the relation the column lives in. `None` means the
    /// resource itself, `Some` is a spread embed joined into the same row.
    pub from: Option<String>,
    /// Key of the column in the JSON output.
    pub output_name: String,
    /// The value reaches JSON as a number (`NUMBER`/`INTEGER`, or a numeric
    /// `cast=`). Used by the legacy assembly, which builds the document itself.
    pub numeric: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedFilter {
    pub column: String,
    /// JSON path applied to the column (`?data->>name=eq.x`).
    pub json_path: Vec<JsonOperation>,
    pub op: OpExpr,
}

#[derive(Debug, Clone)]
pub struct ResolvedOrder {
    pub column: String,
    /// JSON path applied to the column (`?order=data->>name`).
    pub json_path: Vec<JsonOperation>,
    pub direction: Option<OrderDirection>,
    pub nulls: Option<OrderNulls>,
}

#[derive(Debug, Clone)]
pub enum ResolvedLogicNode {
    Leaf {
        column: String,
        json_path: Vec<JsonOperation>,
        op: OpExpr,
    },
    Tree(ResolvedLogicTree),
}

#[derive(Debug, Clone)]
pub struct ResolvedLogicTree {
    pub negate: bool,
    pub op: crate::query::LogicOperator,
    pub children: Vec<ResolvedLogicNode>,
}

/// A `...relation(*)` embed: the child row is joined into the parent row and
/// its columns are flattened into the parent JSON object.
#[derive(Debug, Clone)]
pub struct ResolvedJoin {
    /// SQL alias of the joined relation.
    pub alias: String,
    pub schema: String,
    pub relation: String,
    /// Relationship from the parent resource to the joined one.
    pub relationship: Relationship,
    pub join_type: JoinType,
    pub filters: Vec<ResolvedFilter>,
    pub logic: Vec<ResolvedLogicTree>,
}

/// How an embedded resource is attached to its parent.
#[derive(Debug, Clone)]
pub struct EmbedInfo {
    /// Key under which the child appears in the parent JSON document.
    pub key: String,
    pub cardinality: Cardinality,
    pub join_type: JoinType,
    /// Relationship from the parent resource to the embedded one.
    pub relationship: Relationship,
}

#[derive(Debug, Clone)]
pub struct ReadPlan {
    pub schema: String,
    pub relation: String,
    /// Key of this resource inside the parent JSON document; `None` at the
    /// root.
    pub key: Option<String>,
    pub cardinality: Option<Cardinality>,
    pub join_type: Option<JoinType>,
    pub relationship: Option<Relationship>,
    pub columns: Vec<PlanColumn>,
    /// Spread embeds joined into this resource's row.
    pub joins: Vec<ResolvedJoin>,
    /// Nested embeds rendered as correlated subqueries.
    pub embeds: Vec<ReadPlan>,
    pub filters: Vec<ResolvedFilter>,
    pub logic: Vec<ResolvedLogicTree>,
    pub order: Vec<ResolvedOrder>,
    pub range: RangeQuery,
    pub count: Option<CountKind>,
    /// `nulls=stripped` media type parameter: emit `ABSENT ON NULL`.
    pub nulls_stripped: bool,
    /// Server predates `OFFSET`/`FETCH` (Oracle < 12.1): pagination wraps the
    /// statement in a `ROWNUM` window instead.
    pub legacy: bool,
}

impl ReadPlan {
    pub fn build(
        cache: &SchemaCache,
        relation: &Relation,
        params: &crate::query::QueryParams,
        range: RangeQuery,
        count: Option<CountKind>,
        nulls_stripped: bool,
        max_rows: Option<u64>,
    ) -> Result<Self, ApiError> {
        let mut builder = Builder {
            cache,
            params,
            next_spread_alias: 0,
            consumed: Vec::new(),
            max_rows,
        };
        let plan = builder.build(
            relation,
            &params.select,
            &Vec::new(),
            range,
            count,
            nulls_stripped,
            None,
        )?;
        builder.ensure_all_parameters_used()?;
        Ok(plan)
    }
}

/// `db-max-rows` caps every range of the plan, like PostgREST's
/// `treeRestrictRange`: the upper bound never goes past `max_rows` rows from the
/// requested offset.
fn clamp_range(max_rows: Option<u64>, range: RangeQuery) -> RangeQuery {
    match max_rows {
        Some(max) => RangeQuery {
            offset: range.offset,
            limit: Some(range.limit.map_or(max, |limit| limit.min(max))),
        },
        None => range,
    }
}

struct Builder<'a> {
    cache: &'a SchemaCache,
    params: &'a crate::query::QueryParams,
    next_spread_alias: usize,
    /// Parameter paths (`a.b`) already attached to a resource.
    consumed: Vec<EmbedPath>,
    max_rows: Option<u64>,
}

impl Builder<'_> {
    #[allow(clippy::too_many_arguments)]
    fn build(
        &mut self,
        relation: &Relation,
        items: &[SelectItem],
        path: &EmbedPath,
        range: RangeQuery,
        count: Option<CountKind>,
        nulls_stripped: bool,
        embed: Option<EmbedInfo>,
    ) -> Result<ReadPlan, ApiError> {
        let range = clamp_range(self.max_rows, range);
        let mut plan = ReadPlan {
            schema: relation.schema.clone(),
            relation: relation.name.clone(),
            key: embed.as_ref().map(|info| info.key.clone()),
            cardinality: embed.as_ref().map(|info| info.cardinality),
            join_type: embed.as_ref().map(|info| info.join_type),
            relationship: embed.as_ref().map(|info| info.relationship.clone()),
            columns: Vec::new(),
            joins: Vec::new(),
            embeds: Vec::new(),
            filters: Vec::new(),
            logic: Vec::new(),
            order: Vec::new(),
            range,
            count,
            nulls_stripped,
            legacy: self.cache.legacy(),
        };

        if items.is_empty() {
            plan.columns = columns_of(relation, None);
        } else {
            for item in items {
                match item {
                    SelectItem::Field(field) => {
                        if field.field.name == "*" {
                            if field.aggregate == Some(AggregateFunction::Count) {
                                plan.columns.push(PlanColumn {
                                    column: None,
                                    json_path: Vec::new(),
                                    cast: None,
                                    aggregate: Some(AggregateFunction::Count),
                                    aggregate_cast: field.aggregate_cast.clone(),
                                    from: None,
                                    output_name: field
                                        .alias
                                        .clone()
                                        .unwrap_or_else(|| "count".to_string()),
                                    numeric: true,
                                });
                                continue;
                            }
                            if field.aggregate.is_some() {
                                return Err(ApiError::aggregates_not_allowed());
                            }
                            plan.columns.extend(columns_of(relation, None));
                            continue;
                        }
                        plan.columns.push(resolved_field(relation, field, None)?);
                    }
                    SelectItem::Relation(item) => {
                        let relationship =
                            self.relationship(relation, &item.name, item.hint.as_deref())?;
                        let child = self.relation_of(&relationship)?;
                        let key = item.alias.clone().unwrap_or_else(|| item.name.clone());
                        let child_path = extend_path(path, &key);
                        let child_range = self.params.range_for(&child_path).unwrap_or_default();
                        self.mark_used(&child_path);
                        let embed = EmbedInfo {
                            key,
                            cardinality: relationship.cardinality,
                            join_type: item.join_type.unwrap_or(JoinType::Left),
                            relationship,
                        };
                        let child_plan = self.build(
                            &child,
                            &item.children,
                            &child_path,
                            child_range,
                            None,
                            nulls_stripped,
                            Some(embed),
                        )?;
                        plan.embeds.push(child_plan);
                    }
                    SelectItem::Spread(spread) => {
                        self.spread(&mut plan, relation, spread, path)?;
                    }
                }
            }
        }

        for filter in self.params.filters.iter().filter(|f| f.path == *path) {
            plan.filters.push(ResolvedFilter {
                column: resolve_column(relation, &filter.field.name)?.name.clone(),
                json_path: filter.field.json_path.clone(),
                op: filter.op.clone(),
            });
        }
        for (tree_path, tree) in self.params.logic.iter().filter(|(p, _)| *p == *path) {
            let _ = tree_path;
            plan.logic.push(resolve_logic_tree(relation, tree)?);
        }
        if let Some((_, terms)) = self.params.order.iter().find(|(p, _)| *p == *path) {
            for term in terms {
                if term.relation.is_some() {
                    return Err(ApiError::not_implemented(
                        "ordering by a column of an embedded resource is not implemented yet",
                    ));
                }
                plan.order.push(ResolvedOrder {
                    column: resolve_column(relation, &term.field.name)?.name.clone(),
                    json_path: term.field.json_path.clone(),
                    direction: term.direction,
                    nulls: term.nulls,
                });
            }
        }
        self.mark_used(path);

        Ok(plan)
    }

    /// `select=...rel(...)`: join the relation and flatten its columns.
    fn spread(
        &mut self,
        plan: &mut ReadPlan,
        relation: &Relation,
        spread: &crate::query::SelectSpread,
        path: &EmbedPath,
    ) -> Result<(), ApiError> {
        let relationship = self.relationship(relation, &spread.name, spread.hint.as_deref())?;
        let child = self.relation_of(&relationship)?;
        let child_path = extend_path(path, &spread.name);
        if self.params.range_for(&child_path).is_some() {
            return Err(ApiError::not_implemented(
                "limit/offset on a spread embed is not implemented yet",
            ));
        }
        if self.params.order.iter().any(|(p, _)| *p == child_path) {
            return Err(ApiError::not_implemented(
                "ordering of a spread embed is not implemented yet",
            ));
        }
        if spread
            .children
            .iter()
            .any(|item| !matches!(item, SelectItem::Field(_)))
        {
            return Err(ApiError::not_implemented(
                "only plain columns can be spread from an embedded resource",
            ));
        }

        self.next_spread_alias += 1;
        let alias = format!("sp{}", self.next_spread_alias);
        let mut join = ResolvedJoin {
            alias: alias.clone(),
            schema: child.schema.clone(),
            relation: child.name.clone(),
            relationship,
            join_type: spread.join_type.unwrap_or(JoinType::Left),
            filters: Vec::new(),
            logic: Vec::new(),
        };
        for filter in self.params.filters.iter().filter(|f| f.path == child_path) {
            join.filters.push(ResolvedFilter {
                column: resolve_column(&child, &filter.field.name)?.name.clone(),
                json_path: filter.field.json_path.clone(),
                op: filter.op.clone(),
            });
        }
        for (_, tree) in self.params.logic.iter().filter(|(p, _)| *p == child_path) {
            join.logic.push(resolve_logic_tree(&child, tree)?);
        }
        self.mark_used(&child_path);

        if spread.children.is_empty() {
            plan.columns
                .extend(columns_of(&child, Some(alias.as_str())));
        } else {
            for item in &spread.children {
                let SelectItem::Field(field) = item else {
                    unreachable!("relation children are rejected above");
                };
                plan.columns
                    .push(resolved_field(&child, field, Some(alias.as_str()))?);
            }
        }
        plan.joins.push(join);
        Ok(())
    }

    fn relationship(
        &self,
        relation: &Relation,
        name: &str,
        hint: Option<&str>,
    ) -> Result<Relationship, ApiError> {
        Ok(self
            .cache
            .relationship(&relation.schema, &relation.name, name, hint)?
            .clone())
    }

    fn relation_of(&self, relationship: &Relationship) -> Result<Relation, ApiError> {
        self.cache
            .relation(&relationship.target_schema, &relationship.target_table)
            .cloned()
            .ok_or_else(|| {
                ApiError::table_not_found(&relationship.target_schema, &relationship.target_table)
            })
    }

    fn mark_used(&mut self, path: &EmbedPath) {
        if !self.consumed.iter().any(|used| used == path) {
            self.consumed.push(path.clone());
        }
    }

    /// PostgREST rejects parameters that target a resource that is not part of
    /// the `select` list (PGRST108).
    fn ensure_all_parameters_used(&self) -> Result<(), ApiError> {
        let mut paths: Vec<&EmbedPath> = Vec::new();
        for filter in &self.params.filters {
            paths.push(&filter.path);
        }
        for (path, _) in &self.params.logic {
            paths.push(path);
        }
        for (path, _) in &self.params.order {
            paths.push(path);
        }
        for path in self.params.ranges.keys() {
            paths.push(path);
        }
        for path in paths {
            if path.is_empty() || self.consumed.iter().any(|used| used == path) {
                continue;
            }
            return Err(ApiError::not_embedded(&path.join("."), None));
        }
        Ok(())
    }
}

fn extend_path(path: &EmbedPath, segment: &str) -> EmbedPath {
    let mut extended = path.clone();
    extended.push(segment.to_string());
    extended
}

fn columns_of(relation: &Relation, from: Option<&str>) -> Vec<PlanColumn> {
    relation
        .columns
        .iter()
        .map(|column| PlanColumn {
            column: Some(column.name.clone()),
            json_path: Vec::new(),
            cast: None,
            aggregate: None,
            aggregate_cast: None,
            from: from.map(str::to_string),
            output_name: column.name.clone(),
            numeric: matches!(column.data_type, ColumnType::Number | ColumnType::Integer),
        })
        .collect()
}

fn resolved_field(
    relation: &Relation,
    field: &crate::query::SelectField,
    from: Option<&str>,
) -> Result<PlanColumn, ApiError> {
    let column = resolve_column(relation, &field.field.name)?;
    let default_output = field
        .aggregate
        .as_ref()
        .map(|function| aggregate_name(function).to_string())
        .unwrap_or_else(|| column.name.clone());
    Ok(PlanColumn {
        column: Some(column.name.clone()),
        json_path: field.field.json_path.clone(),
        cast: field.cast.clone(),
        aggregate: field.aggregate,
        aggregate_cast: field.aggregate_cast.clone(),
        from: from.map(str::to_string),
        output_name: field.alias.clone().unwrap_or(default_output),
        numeric: matches!(column.data_type, ColumnType::Number | ColumnType::Integer),
    })
}

fn resolve_column<'a>(relation: &'a Relation, name: &str) -> Result<&'a Column, ApiError> {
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

fn aggregate_name(function: &AggregateFunction) -> &'static str {
    match function {
        AggregateFunction::Sum => "sum",
        AggregateFunction::Avg => "avg",
        AggregateFunction::Count => "count",
        AggregateFunction::Max => "max",
        AggregateFunction::Min => "min",
    }
}

fn resolve_logic_tree(
    relation: &Relation,
    tree: &LogicTree,
) -> Result<ResolvedLogicTree, ApiError> {
    let children = tree
        .children
        .iter()
        .map(|child| match child {
            LogicNode::Leaf { field, op } => Ok(ResolvedLogicNode::Leaf {
                column: resolve_column(relation, &field.name)?.name.clone(),
                json_path: field.json_path.clone(),
                op: op.clone(),
            }),
            LogicNode::Tree(inner) => Ok(ResolvedLogicNode::Tree(resolve_logic_tree(
                relation, inner,
            )?)),
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(ResolvedLogicTree {
        negate: tree.negate,
        op: tree.op,
        children,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::range::RangeQuery;
    use crate::config::IdentifierCase;
    use crate::query::QueryParams;
    use crate::schema::{ColumnType, RelationKind};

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
            columns: vec![column("ID"), column("TITLE"), column("PROJECT_ID")],
            primary_key: vec!["ID".into()],
        });
        cache.insert_relation(Relation {
            schema: "API".into(),
            name: "PROJECTS".into(),
            kind: RelationKind::Table,
            columns: vec![column("ID"), column("NAME")],
            primary_key: vec!["ID".into()],
        });
        cache.insert_relationship(Relationship {
            constraint_name: "FK_TODOS_PROJECT".into(),
            source_schema: "API".into(),
            source_table: "TODOS".into(),
            source_columns: vec!["PROJECT_ID".into()],
            target_schema: "API".into(),
            target_table: "PROJECTS".into(),
            target_columns: vec!["ID".into()],
            cardinality: Cardinality::ManyToOne,
        });
        cache.insert_relationship(Relationship {
            constraint_name: "FK_TODOS_PROJECT".into(),
            source_schema: "API".into(),
            source_table: "PROJECTS".into(),
            source_columns: vec!["ID".into()],
            target_schema: "API".into(),
            target_table: "TODOS".into(),
            target_columns: vec!["PROJECT_ID".into()],
            cardinality: Cardinality::OneToMany,
        });
        cache
    }

    fn plan_for(table: &str, select: &str, query: &str) -> Result<ReadPlan, ApiError> {
        let cache = cache();
        let mut pairs = vec![("select".to_string(), Some(select.to_string()))];
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap();
            pairs.push((key.to_string(), Some(value.to_string())));
        }
        let params = QueryParams::parse(&pairs)?;
        let relation = cache.relation("API", table).unwrap();
        ReadPlan::build(
            &cache,
            relation,
            &params,
            RangeQuery::all(),
            None,
            false,
            None,
        )
    }

    fn plan(select: &str, query: &str) -> Result<ReadPlan, ApiError> {
        plan_for("todos", select, query)
    }

    #[test]
    fn resolves_many_to_one_embeds() {
        let plan = plan("id,projects(name)", "").unwrap();
        assert_eq!(plan.embeds.len(), 1);
        let embed = &plan.embeds[0];
        assert_eq!(embed.key.as_deref(), Some("projects"));
        assert_eq!(embed.cardinality, Some(Cardinality::ManyToOne));
        assert_eq!(embed.relation, "PROJECTS");
        assert_eq!(embed.columns.len(), 1);
        assert_eq!(embed.columns[0].column.as_deref(), Some("NAME"));
    }

    #[test]
    fn resolves_one_to_many_embeds_with_their_own_parameters() {
        let plan = plan_for(
            "projects",
            "id,todos(id)",
            "todos.limit=5&todos.id=gt.1&todos.order=id.desc",
        )
        .unwrap();
        let embed = &plan.embeds[0];
        assert_eq!(embed.cardinality, Some(Cardinality::OneToMany));
        assert_eq!(embed.range.limit, Some(5));
        assert_eq!(embed.filters.len(), 1);
        assert_eq!(embed.filters[0].column, "ID");
        assert_eq!(embed.order.len(), 1);
        assert_eq!(embed.order[0].column, "ID");
    }

    #[test]
    fn inner_join_is_kept_on_the_embed() {
        let plan = plan("id,projects!inner(name)", "").unwrap();
        assert_eq!(plan.embeds[0].join_type, Some(JoinType::Inner));
    }

    #[test]
    fn unknown_embed_paths_are_rejected() {
        let err = plan("id", "nope.id=eq.1").unwrap_err();
        assert_eq!(err.code, "PGRST108");
    }

    #[test]
    fn spread_relations_become_joins() {
        let plan = plan("id,...projects(name)", "").unwrap();
        assert_eq!(plan.joins.len(), 1);
        assert_eq!(plan.joins[0].alias, "sp1");
        assert_eq!(plan.joins[0].relation, "PROJECTS");
        let spread_column = plan
            .columns
            .iter()
            .find(|column| column.column.as_deref() == Some("NAME"))
            .expect("spread column");
        assert_eq!(spread_column.from.as_deref(), Some("sp1"));
        assert_eq!(spread_column.output_name, "NAME");
    }

    #[test]
    fn missing_relationships_are_reported() {
        let err = plan("id,nope(*)", "").unwrap_err();
        assert_eq!(err.code, "PGRST200");
    }

    #[test]
    fn filters_and_order_keep_the_json_path_of_their_field() {
        let resolved = plan("id", "title->>name=eq.x&order=title->name.asc").unwrap();
        assert_eq!(
            resolved.filters[0].json_path,
            vec![JsonOperation::DoubleArrow(crate::query::JsonOperand::Key(
                "name".into()
            ))]
        );
        assert_eq!(resolved.filters[0].column, "TITLE");
        assert_eq!(
            resolved.order[0].json_path,
            vec![JsonOperation::Arrow(crate::query::JsonOperand::Key(
                "name".into()
            ))]
        );

        let logic = plan("id", "or=(title->>name.eq.x)").unwrap();
        let leaf = &logic.logic[0].children[0];
        match leaf {
            ResolvedLogicNode::Leaf { json_path, .. } => assert_eq!(json_path.len(), 1),
            ResolvedLogicNode::Tree(_) => panic!("expected a leaf"),
        }
    }

    #[test]
    fn aggregate_fields_keep_their_alias() {
        let aggregated = plan("count(),items:title.count()", "").unwrap();
        assert_eq!(aggregated.columns[0].output_name, "count");
        assert_eq!(
            aggregated.columns[1].aggregate,
            Some(AggregateFunction::Count)
        );
        assert_eq!(aggregated.columns[1].output_name, "items");

        let err = plan("amount.sum()", "").unwrap_err();
        assert_eq!(err.code, "PGRST204");
    }
}
