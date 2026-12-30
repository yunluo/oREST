//! URL query string grammar.
//!
//! The grammar is a faithful re-implementation of
//! `PostgREST/ApiRequest/QueryParams.hs`. Every accepted token, and the
//! precedence between operators, follows the reference implementation so that
//! the same URLs keep working against Oracle.

pub mod field;
pub mod filter;
pub mod logic;
pub mod order;
pub mod parser;
pub mod select;

use std::collections::HashMap;

use crate::api::range::RangeQuery;
use crate::error::ApiError;

pub use field::{Field, JsonOperand, JsonOperation};
pub use filter::{
    FtsOperator, IsValue, OpExpr, Operation, QuantOperator, Quantifier, SimpleOperator,
};
pub use logic::{LogicNode, LogicOperator, LogicTree};
pub use order::{OrderDirection, OrderNulls, OrderTerm};
pub use parser::QpError;
pub use select::{
    AggregateFunction, JoinType, SelectField, SelectItem, SelectRelation, SelectSpread,
};

/// Path of embedded resources a parameter applies to, for example
/// `["actors", "roles"]` for `actors.roles.order=id`.
pub type EmbedPath = Vec<String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub path: EmbedPath,
    pub field: Field,
    pub op: OpExpr,
}

#[derive(Debug, Clone, Default)]
pub struct QueryParams {
    pub select: Vec<SelectItem>,
    pub filters: Vec<Filter>,
    pub order: Vec<(EmbedPath, Vec<OrderTerm>)>,
    pub ranges: HashMap<EmbedPath, RangeQuery>,
    pub logic: Vec<(EmbedPath, LogicTree)>,
    pub columns: Option<Vec<String>>,
    pub on_conflict: Option<Vec<String>>,
}

impl QueryParams {
    /// Splits raw query string pairs into `select`/`columns`/`on_conflict`,
    /// embedded `order`/`limit`/`offset`/`and`/`or` and column filters, exactly
    /// like `parseQueryParams` does in PostgREST.
    pub fn parse(pairs: &[(String, Option<String>)]) -> Result<Self, ApiError> {
        let mut params = Self::default();
        let mut ranges_by_path: HashMap<EmbedPath, RangeQuery> = HashMap::new();
        let mut order_seen: Vec<EmbedPath> = Vec::new();

        for (key, value) in pairs {
            let Some(value) = value else { continue };

            match key.as_str() {
                "select" => {
                    params.select = select::parse_select(value).map_err(to_api_error)?;
                    continue;
                }
                "columns" => {
                    params.columns = Some(
                        parser::split_csv(value)
                            .into_iter()
                            .map(|column| field::parse_field_str(&column).map(|f| f.name))
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(to_api_error)?,
                    );
                    continue;
                }
                "on_conflict" => {
                    params.on_conflict = Some(
                        parser::split_csv(value)
                            .into_iter()
                            .map(|column| field::parse_field_str(&column).map(|f| f.name))
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(to_api_error)?,
                    );
                    continue;
                }
                _ => {}
            }

            let (path, last) = parse_tree_path(key)?;
            match last.as_str() {
                "order" => {
                    let terms = order::parse_order(value).map_err(to_api_error)?;
                    if !order_seen.contains(&path) {
                        order_seen.push(path.clone());
                        params.order.push((path, terms));
                    }
                }
                "limit" => {
                    let limit = RangeQuery::from_params(Some(value), None)?;
                    if let Some(limit) = limit {
                        merge_range(&mut ranges_by_path, path, limit, true);
                    }
                }
                "offset" => {
                    let offset = RangeQuery::from_params(None, Some(value))?;
                    if let Some(offset) = offset {
                        merge_range(&mut ranges_by_path, path, offset, false);
                    }
                }
                "and" | "or" | "not.and" | "not.or" => {
                    let tree = logic::parse_logic_tree(&last, value).map_err(to_api_error)?;
                    params.logic.push((path, tree));
                }
                _ => {
                    // A column filter, possibly on a JSON path or on an
                    // embedded resource: `?data->>name=eq.x`,
                    // `?actors.role=eq.admin`.
                    let field = field::parse_field_str(&last).map_err(to_api_error)?;
                    let op = filter::parse_op_expr(value).map_err(to_api_error)?;
                    params.filters.push(Filter { path, field, op });
                }
            }
        }

        params.ranges = ranges_by_path;
        Ok(params)
    }

    pub fn range_for(&self, path: &[String]) -> Option<RangeQuery> {
        self.ranges.get(path).copied()
    }
}

/// Splits `actors.roles.id` into (`["actors", "roles"]`, `"id"`).
pub fn parse_tree_path(key: &str) -> Result<(EmbedPath, String), ApiError> {
    // The last segment may carry a JSON path, but PostgREST only applies the
    // tree path split on `.` before the field, so split on dots that are not
    // part of a quoted identifier.
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in key.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            '.' if !in_quotes => {
                segments.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    segments.push(current);

    // `not.and` / `not.or` are logic parameters: keep the negation token
    // attached to the operator.
    if segments.len() >= 2 {
        let last = segments.last().unwrap().clone();
        let previous = segments[segments.len() - 2].clone();
        if previous == "not" && (last == "and" || last == "or") {
            segments.pop();
            segments.pop();
            segments.push(format!("not.{last}"));
        }
    }

    let last = segments.pop().ok_or_else(|| {
        ApiError::query_param(
            format!("failed to parse tree path ({})", parser::echo(key)),
            "unexpected empty path",
        )
    })?;
    Ok((segments, last))
}

fn merge_range(
    ranges: &mut HashMap<EmbedPath, RangeQuery>,
    path: EmbedPath,
    incoming: RangeQuery,
    is_limit: bool,
) {
    match ranges.get_mut(&path) {
        None => {
            ranges.insert(path, incoming);
        }
        Some(existing) => {
            if is_limit {
                existing.limit = incoming.limit;
            } else {
                existing.offset = incoming.offset;
            }
        }
    }
}

pub(crate) fn to_api_error(error: QpError) -> ApiError {
    ApiError::query_param(error.message, error.details)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), Some(v.to_string())))
            .collect()
    }

    #[test]
    fn classifies_parameters() {
        let params = QueryParams::parse(&pairs(&[
            ("select", "id,name"),
            ("order", "id.desc"),
            ("limit", "10"),
            ("offset", "20"),
            ("id", "eq.1"),
            ("actors.role", "eq.admin"),
            ("actors.limit", "5"),
        ]))
        .unwrap();

        assert_eq!(params.select.len(), 2);
        assert_eq!(params.order.len(), 1);
        assert_eq!(params.filters.len(), 2);
        assert_eq!(params.filters[1].path, vec!["actors".to_string()]);
        assert_eq!(params.range_for(&[]).unwrap().offset, 20);
        assert_eq!(params.range_for(&[]).unwrap().limit, Some(10));
        assert_eq!(
            params.range_for(&["actors".to_string()]).unwrap().limit,
            Some(5)
        );
    }

    #[test]
    fn detects_not_and_tree_path() {
        let (path, last) = parse_tree_path("not.and").unwrap();
        assert!(path.is_empty());
        assert_eq!(last, "not.and");

        let (path, last) = parse_tree_path("actors.not.or").unwrap();
        assert_eq!(path, vec!["actors".to_string()]);
        assert_eq!(last, "not.or");
    }

    #[test]
    fn negated_logic_trees_parse_end_to_end() {
        let params = QueryParams::parse(&pairs(&[("not.and", "(id.eq.1,id.eq.2)")])).unwrap();
        assert_eq!(params.logic.len(), 1);
        assert!(params.logic[0].1.negate);
        assert!(params.logic[0].0.is_empty());

        let params = QueryParams::parse(&pairs(&[("actors.not.or", "(id.eq.1,id.eq.2)")])).unwrap();
        assert_eq!(params.logic[0].0, vec!["actors".to_string()]);
        assert!(params.logic[0].1.negate);
    }

    #[test]
    fn empty_values_are_skipped_like_missing_ones() {
        let params = QueryParams::parse(&[("id".to_string(), None)]).unwrap();
        assert!(params.filters.is_empty());
    }

    #[test]
    fn invalid_filter_is_reported_as_pgrst100() {
        let err = QueryParams::parse(&pairs(&[("id", "nope")])).unwrap_err();
        assert_eq!(err.code, "PGRST100");
    }
}
