//! `and`/`or`/`not` trees: `?or=(id.eq.1,id.eq.2)`, `?not.and=(...)`,
//! `?actors.or=(role.eq.admin,role.eq.owner)`.

use super::field::{self, Field};
use super::filter::{self, OpExpr, Operation};
use super::parser::{Parser, QpError, echo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicOperator {
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogicNode {
    Leaf { field: Field, op: OpExpr },
    Tree(LogicTree),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicTree {
    pub negate: bool,
    pub op: LogicOperator,
    pub children: Vec<LogicNode>,
}

/// `token` is the query parameter name (`and`, `or`, `not.and`, ...) and
/// `value` is the parenthesised expression.
pub fn parse_logic_tree(token: &str, value: &str) -> Result<LogicTree, QpError> {
    let combined = format!("{token}{value}");
    let mut parser = Parser::new(&combined);
    let tree = parse_tree(&mut parser)?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err(QpError {
            message: format!("failed to parse logic tree ({})", echo(value)),
            details: QpError::unexpected(
                &parser
                    .rest()
                    .chars()
                    .next()
                    .map(String::from)
                    .unwrap_or_default(),
                "end of input",
            ),
        });
    }
    Ok(tree)
}

fn parse_tree(parser: &mut Parser<'_>) -> Result<LogicTree, QpError> {
    let negate = parser.eat("not.");
    let op = if parser.eat("and") {
        LogicOperator::And
    } else if parser.eat("or") {
        LogicOperator::Or
    } else {
        return Err(QpError {
            message: format!("failed to parse logic tree ({})", echo(parser.input())),
            details: QpError::unexpected(
                &parser
                    .rest()
                    .chars()
                    .next()
                    .map(String::from)
                    .unwrap_or_default(),
                "logic operator (and, or)",
            ),
        });
    };
    parser.skip_ws();
    if !parser.eat_char('(') {
        return Err(QpError {
            message: format!("failed to parse logic tree ({})", echo(parser.input())),
            details: "expecting \"(\"".to_string(),
        });
    }

    let mut children = Vec::new();
    loop {
        parser.skip_ws();
        if parser.eat_char(')') {
            break;
        }
        children.push(parse_child(parser)?);
        parser.skip_ws();
        if parser.eat_char(',') {
            continue;
        }
        if parser.eat_char(')') {
            break;
        }
        return Err(QpError {
            message: format!("failed to parse logic tree ({})", echo(parser.input())),
            details: "expecting \",\" or \")\"".to_string(),
        });
    }

    Ok(LogicTree {
        negate,
        op,
        children,
    })
}

fn parse_child(parser: &mut Parser<'_>) -> Result<LogicNode, QpError> {
    parser.skip_ws();
    let starts_nested = ["not.and", "not.or", "and(", "or("]
        .iter()
        .any(|prefix| parser.starts_with(prefix));
    if starts_nested {
        return Ok(LogicNode::Tree(parse_tree(parser)?));
    }

    let field = field::parse_field(parser)?;
    if !parser.eat_char('.') {
        return Err(QpError {
            message: format!("failed to parse logic tree ({})", echo(parser.input())),
            details: "expecting delimiter (.) after the field name".to_string(),
        });
    }
    let operator_start = parser.pos();
    skip_leaf_operator(parser);
    let operator = &parser.input()[operator_start..parser.pos()];
    let op = filter::parse_op_expr(operator)?;
    Ok(LogicNode::Leaf {
        field,
        op: unquote_values(op),
    })
}

/// Consumes `op.value`, where the value may be double quoted and therefore
/// contain `,` or `)`.
fn skip_leaf_operator(parser: &mut Parser<'_>) {
    loop {
        match parser.peek() {
            None => return,
            Some(',') | Some(')') => return,
            Some('"') => {
                if parser.parse_quoted().is_err() {
                    return;
                }
            }
            Some(_) => {
                parser.bump();
            }
        }
    }
}

fn unquote_values(op: OpExpr) -> OpExpr {
    let operation = match op.op {
        Operation::Op(operator, value) => Operation::Op(operator, unquote(&value)),
        Operation::OpQuant(operator, quantifier, value) => {
            Operation::OpQuant(operator, quantifier, unquote(&value))
        }
        Operation::IsDistinctFrom(value) => Operation::IsDistinctFrom(unquote(&value)),
        Operation::In(values) => {
            Operation::In(values.into_iter().map(|value| unquote(&value)).collect())
        }
        Operation::Fts(operator, language, value) => {
            Operation::Fts(operator, language, unquote(&value))
        }
        Operation::Is(value) => Operation::Is(value),
    };
    OpExpr {
        negate: op.negate,
        op: operation,
    }
}

fn unquote(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::filter::{Operation, QuantOperator};

    #[test]
    fn parses_flat_tree() {
        let tree = parse_logic_tree("or", "(id.eq.1,id.eq.2)").unwrap();
        assert_eq!(tree.op, LogicOperator::Or);
        assert_eq!(tree.children.len(), 2);
        match &tree.children[0] {
            LogicNode::Leaf { field, op } => {
                assert_eq!(field.name, "id");
                assert_eq!(
                    op.op,
                    Operation::OpQuant(QuantOperator::Eq, None, "1".into())
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_nested_tree_with_negation() {
        let tree = parse_logic_tree("not.and", "(a.eq.1,or(b.eq.2,c.eq.3))").unwrap();
        assert!(tree.negate);
        assert_eq!(tree.op, LogicOperator::And);
        assert_eq!(tree.children.len(), 2);
        match &tree.children[1] {
            LogicNode::Tree(inner) => {
                assert_eq!(inner.op, LogicOperator::Or);
                assert_eq!(inner.children.len(), 2);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parses_quoted_leaf_values() {
        let tree = parse_logic_tree("and", r#"(name.eq."a,b")"#).unwrap();
        match &tree.children[0] {
            LogicNode::Leaf { op, .. } => {
                assert_eq!(
                    op.op,
                    Operation::OpQuant(QuantOperator::Eq, None, "a,b".into())
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn rejects_unknown_logic_operator() {
        assert!(parse_logic_tree("xor", "(id.eq.1)").is_err());
    }
}
