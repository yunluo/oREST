//! `select=` grammar: fields, casts, aggregates, embedded resources and the
//! spread operator.

use super::field::{self, Field};
use super::parser::{Parser, QpError, echo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFunction {
    Sum,
    Avg,
    Count,
    Max,
    Min,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
    Inner,
    Left,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectField {
    pub field: Field,
    pub cast: Option<String>,
    pub aggregate: Option<AggregateFunction>,
    pub aggregate_cast: Option<String>,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectRelation {
    pub name: String,
    pub alias: Option<String>,
    pub hint: Option<String>,
    pub join_type: Option<JoinType>,
    pub children: Vec<SelectItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectSpread {
    pub name: String,
    pub hint: Option<String>,
    pub join_type: Option<JoinType>,
    pub children: Vec<SelectItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectItem {
    Field(SelectField),
    Relation(SelectRelation),
    Spread(SelectSpread),
}

impl SelectItem {
    pub fn alias(&self) -> Option<&str> {
        match self {
            Self::Field(field) => field.alias.as_deref(),
            Self::Relation(relation) => relation.alias.as_deref(),
            Self::Spread(_) => None,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Field(field) => &field.field.name,
            Self::Relation(relation) => &relation.name,
            Self::Spread(spread) => &spread.name,
        }
    }
}

pub fn parse_select(input: &str) -> Result<Vec<SelectItem>, QpError> {
    let mut parser = Parser::new(input);
    let items = parse_forest(&mut parser)?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err(QpError {
            message: format!("failed to parse select parameter ({})", echo(input)),
            details: QpError::unexpected(
                &parser
                    .rest()
                    .chars()
                    .next()
                    .map(String::from)
                    .unwrap_or_default(),
                "\",\" or end of input",
            ),
        });
    }
    Ok(items)
}

fn parse_forest(parser: &mut Parser<'_>) -> Result<Vec<SelectItem>, QpError> {
    let mut items = Vec::new();
    parser.skip_ws();
    if parser.is_eof() || parser.peek() == Some(')') {
        return Ok(items);
    }
    loop {
        items.push(parse_item(parser)?);
        parser.skip_ws();
        if parser.eat_char(',') {
            parser.skip_ws();
            continue;
        }
        break;
    }
    Ok(items)
}

fn parse_item(parser: &mut Parser<'_>) -> Result<SelectItem, QpError> {
    parser.skip_ws();

    if parser.starts_with("...") {
        parser.eat("...");
        let name = field::parse_field_name(parser)?;
        let (hint, join_type) = parse_embed_params(parser)?;
        parser.skip_ws();
        if !parser.eat_char('(') {
            return Err(QpError {
                message: format!(
                    "failed to parse select parameter ({})",
                    echo(parser.input())
                ),
                details: "expecting \"(\" after the spread relation".to_string(),
            });
        }
        let children = parse_forest(parser)?;
        if !parser.eat_char(')') {
            return Err(QpError {
                message: format!(
                    "failed to parse select parameter ({})",
                    echo(parser.input())
                ),
                details: "expecting \")\"".to_string(),
            });
        }
        return Ok(SelectItem::Spread(SelectSpread {
            name,
            hint,
            join_type,
            children,
        }));
    }

    let checkpoint = parser.pos();
    if let Ok(relation) = parse_relation(parser) {
        return Ok(SelectItem::Relation(relation));
    }
    parser.restore(checkpoint);
    parse_field_item(parser).map(SelectItem::Field)
}

fn parse_relation(parser: &mut Parser<'_>) -> Result<SelectRelation, QpError> {
    let alias = parse_alias(parser)?;
    let name = field::parse_field_name(parser)?;
    if name == "count" || name == "*" {
        return Err(QpError {
            message: format!(
                "failed to parse select parameter ({})",
                echo(parser.input())
            ),
            details: "not a relation".to_string(),
        });
    }
    let (hint, join_type) = parse_embed_params(parser)?;
    parser.skip_ws();
    if !parser.eat_char('(') {
        return Err(QpError {
            message: format!(
                "failed to parse select parameter ({})",
                echo(parser.input())
            ),
            details: "expecting \"(\"".to_string(),
        });
    }
    let children = parse_forest(parser)?;
    if !parser.eat_char(')') {
        return Err(QpError {
            message: format!(
                "failed to parse select parameter ({})",
                echo(parser.input())
            ),
            details: "expecting \")\"".to_string(),
        });
    }
    Ok(SelectRelation {
        name,
        alias,
        hint,
        join_type,
        children,
    })
}

fn parse_field_item(parser: &mut Parser<'_>) -> Result<SelectField, QpError> {
    let alias = parse_alias(parser)?;

    // `count()` is a whole-result aggregate on `*`.
    if parser.starts_with("count()") {
        parser.eat("count()");
        let aggregate_cast = if parser.eat("::") {
            Some(field::parse_identifier(parser)?)
        } else {
            None
        };
        return Ok(SelectField {
            field: Field::new("*"),
            cast: None,
            aggregate: Some(AggregateFunction::Count),
            aggregate_cast,
            alias,
        });
    }

    let field = field::parse_field(parser)?;
    let cast = if parser.eat("::") {
        Some(field::parse_identifier(parser)?)
    } else {
        None
    };

    let mut aggregate = None;
    if parser.peek() == Some('.') {
        let checkpoint = parser.pos();
        parser.bump();
        let function = match parser.take_until(|ch| !ch.is_ascii_alphabetic()) {
            "sum" => Some(AggregateFunction::Sum),
            "avg" => Some(AggregateFunction::Avg),
            "count" => Some(AggregateFunction::Count),
            "max" => Some(AggregateFunction::Max),
            "min" => Some(AggregateFunction::Min),
            _ => None,
        };
        match function {
            Some(function) if parser.eat("()") => aggregate = Some(function),
            _ => parser.restore(checkpoint),
        }
    }
    let aggregate_cast = if parser.eat("::") {
        Some(field::parse_identifier(parser)?)
    } else {
        None
    };

    Ok(SelectField {
        field,
        cast,
        aggregate,
        aggregate_cast,
        alias,
    })
}

fn parse_alias(parser: &mut Parser<'_>) -> Result<Option<String>, QpError> {
    let checkpoint = parser.pos();
    match field::parse_field_name(parser) {
        Ok(name) => {
            if parser.peek() == Some(':') && parser.peek_at(1) != Some(':') {
                parser.bump();
                Ok(Some(name))
            } else {
                parser.restore(checkpoint);
                Ok(None)
            }
        }
        Err(_) => {
            parser.restore(checkpoint);
            Ok(None)
        }
    }
}

fn parse_embed_params(
    parser: &mut Parser<'_>,
) -> Result<(Option<String>, Option<JoinType>), QpError> {
    let mut hint = None;
    let mut join_type = None;
    for _ in 0..2 {
        parser.skip_ws();
        if parser.peek() != Some('!') || parser.starts_with("!=") {
            break;
        }
        let checkpoint = parser.pos();
        parser.bump();
        if parser.eat("inner") {
            join_type = Some(JoinType::Inner);
        } else if parser.eat("left") {
            join_type = Some(JoinType::Left);
        } else {
            match field::parse_field_name(parser) {
                Ok(name) => hint = Some(name),
                Err(_) => {
                    parser.restore(checkpoint);
                    break;
                }
            }
        }
    }
    Ok((hint, join_type))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_star() {
        let items = parse_select("*").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name(), "*");
    }

    #[test]
    fn parses_embedded_relation() {
        let items = parse_select("id,client(id,name)").unwrap();
        assert_eq!(items.len(), 2);
        match &items[1] {
            SelectItem::Relation(relation) => {
                assert_eq!(relation.name, "client");
                assert_eq!(relation.children.len(), 2);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_aliases_hints_and_join_types() {
        let items = parse_select("a:rel!inner!fk(*)").unwrap();
        match &items[0] {
            SelectItem::Relation(relation) => {
                assert_eq!(relation.alias.as_deref(), Some("a"));
                assert_eq!(relation.hint.as_deref(), Some("fk"));
                assert_eq!(relation.join_type, Some(JoinType::Inner));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_casts_and_aggregates() {
        let items = parse_select("total:amount::numeric,items.sum()").unwrap();
        match &items[0] {
            SelectItem::Field(field) => {
                assert_eq!(field.alias.as_deref(), Some("total"));
                assert_eq!(field.cast.as_deref(), Some("numeric"));
            }
            other => panic!("unexpected {other:?}"),
        }
        match &items[1] {
            SelectItem::Field(field) => {
                assert_eq!(field.aggregate, Some(AggregateFunction::Sum));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_count_star() {
        let items = parse_select("count()").unwrap();
        match &items[0] {
            SelectItem::Field(field) => {
                assert_eq!(field.field.name, "*");
                assert_eq!(field.aggregate, Some(AggregateFunction::Count));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_spread_relations() {
        let items = parse_select("*,...client(*)").unwrap();
        match &items[1] {
            SelectItem::Spread(spread) => assert_eq!(spread.name, "client"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_nested_json_paths() {
        let items = parse_select("data->>name").unwrap();
        match &items[0] {
            SelectItem::Field(field) => assert_eq!(field.field.name, "data"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn empty_select_is_allowed() {
        assert!(parse_select("").unwrap().is_empty());
    }
}
