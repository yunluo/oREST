//! `order=` grammar: `id.desc.nullsfirst`, `name`, `clients(name).asc`.

use super::field::{self, Field};
use super::parser::{Parser, QpError, echo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderDirection {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderNulls {
    First,
    Last,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderTerm {
    pub relation: Option<String>,
    pub field: Field,
    pub direction: Option<OrderDirection>,
    pub nulls: Option<OrderNulls>,
}

pub fn parse_order(input: &str) -> Result<Vec<OrderTerm>, QpError> {
    let mut parser = Parser::new(input);
    let mut terms = Vec::new();
    parser.skip_ws();
    if parser.is_eof() {
        return Err(QpError {
            message: format!("failed to parse order ({})", echo(input)),
            details: "expecting a column name".to_string(),
        });
    }
    loop {
        terms.push(parse_term(&mut parser)?);
        parser.skip_ws();
        if parser.eat_char(',') {
            parser.skip_ws();
            continue;
        }
        break;
    }
    if !parser.is_eof() {
        return Err(QpError {
            message: format!("failed to parse order ({})", echo(input)),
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
    Ok(terms)
}

fn parse_term(parser: &mut Parser<'_>) -> Result<OrderTerm, QpError> {
    parser.skip_ws();
    let checkpoint = parser.pos();
    if let Ok(name) = field::parse_field_name(parser) {
        if parser.peek() == Some('(') {
            parser.bump();
            let field = field::parse_field(parser)?;
            parser.skip_ws();
            if !parser.eat_char(')') {
                return Err(QpError {
                    message: format!("failed to parse order ({})", echo(parser.input())),
                    details: "expecting \")\"".to_string(),
                });
            }
            let (direction, nulls) = parse_direction_and_nulls(parser)?;
            return Ok(OrderTerm {
                relation: Some(name),
                field,
                direction,
                nulls,
            });
        }
    }
    parser.restore(checkpoint);

    let field = field::parse_field(parser)?;
    let (direction, nulls) = parse_direction_and_nulls(parser)?;
    Ok(OrderTerm {
        relation: None,
        field,
        direction,
        nulls,
    })
}

fn parse_direction_and_nulls(
    parser: &mut Parser<'_>,
) -> Result<(Option<OrderDirection>, Option<OrderNulls>), QpError> {
    let mut direction = None;
    let mut nulls = None;

    if parser.peek() == Some('.') {
        let checkpoint = parser.pos();
        parser.bump();
        if parser.eat("asc") {
            direction = Some(OrderDirection::Asc);
        } else if parser.eat("desc") {
            direction = Some(OrderDirection::Desc);
        } else {
            parser.restore(checkpoint);
        }
    }
    if parser.peek() == Some('.') {
        let checkpoint = parser.pos();
        parser.bump();
        if parser.eat("nullsfirst") {
            nulls = Some(OrderNulls::First);
        } else if parser.eat("nullslast") {
            nulls = Some(OrderNulls::Last);
        } else {
            parser.restore(checkpoint);
        }
    }
    Ok((direction, nulls))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiple_terms() {
        let terms = parse_order("name,id.desc").unwrap();
        assert_eq!(terms.len(), 2);
        assert_eq!(terms[0].field.name, "name");
        assert_eq!(terms[1].direction, Some(OrderDirection::Desc));
    }

    #[test]
    fn parses_nulls_ordering() {
        let terms = parse_order("name.desc.nullsfirst,id.nullslast").unwrap();
        assert_eq!(terms[0].nulls, Some(OrderNulls::First));
        assert_eq!(terms[1].direction, None);
        assert_eq!(terms[1].nulls, Some(OrderNulls::Last));
    }

    #[test]
    fn parses_relation_terms() {
        let terms = parse_order("clients(name).desc").unwrap();
        assert_eq!(terms[0].relation.as_deref(), Some("clients"));
        assert_eq!(terms[0].field.name, "name");
        assert_eq!(terms[0].direction, Some(OrderDirection::Desc));
    }

    #[test]
    fn parses_json_path_terms() {
        let terms = parse_order("data->key.asc").unwrap();
        assert_eq!(terms[0].field.name, "data");
        assert_eq!(terms[0].field.json_path.len(), 1);
        assert_eq!(terms[0].direction, Some(OrderDirection::Asc));
    }

    #[test]
    fn rejects_trailing_garbage() {
        assert!(parse_order("id.descc").is_err());
    }
}
