//! Column references: `name`, `name->key`, `name->>-1`.

use super::parser::{Parser, QpError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub json_path: Vec<JsonOperation>,
}

impl Field {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            json_path: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonOperation {
    /// `->`
    Arrow(JsonOperand),
    /// `->>`
    DoubleArrow(JsonOperand),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonOperand {
    Key(String),
    Index(i64),
}

pub fn parse_field_str(input: &str) -> Result<Field, QpError> {
    let mut parser = Parser::new(input);
    let field = parse_field(&mut parser)?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err(QpError::new(
            "field",
            input,
            QpError::unexpected(
                &parser
                    .rest()
                    .chars()
                    .next()
                    .map(String::from)
                    .unwrap_or_default(),
                "end of input",
            ),
        ));
    }
    Ok(field)
}

pub fn parse_field(parser: &mut Parser<'_>) -> Result<Field, QpError> {
    let name = parse_field_name(parser)?;
    let json_path = parse_json_path(parser)?;
    Ok(Field { name, json_path })
}

pub fn parse_field_name(parser: &mut Parser<'_>) -> Result<String, QpError> {
    parser.skip_ws();
    if parser.peek() == Some('"') {
        return parser.parse_quoted();
    }
    if parser.peek() == Some('*') {
        parser.bump();
        return Ok("*".to_string());
    }

    let mut name = String::new();
    loop {
        name.push_str(&parse_identifier(parser)?);
        // Dashes join identifiers (`my-table`), but `->` starts a JSON path.
        let is_dash = parser.peek() == Some('-') && !parser.starts_with("->");
        if is_dash {
            parser.bump();
            name.push('-');
            continue;
        }
        break;
    }
    Ok(name)
}

pub fn parse_identifier(parser: &mut Parser<'_>) -> Result<String, QpError> {
    let value = parser.take_until(|ch| !is_identifier_char(ch)).to_string();
    if value.is_empty() {
        return Err(QpError::new(
            "field name",
            parser.input(),
            QpError::unexpected(
                &parser
                    .rest()
                    .chars()
                    .next()
                    .map(String::from)
                    .unwrap_or_default(),
                "field name (* or [a..z0..9_$])",
            ),
        ));
    }
    Ok(value)
}

fn is_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

pub fn parse_json_path(parser: &mut Parser<'_>) -> Result<Vec<JsonOperation>, QpError> {
    let mut path = Vec::new();
    loop {
        let is_double = parser.starts_with("->>");
        if is_double {
            parser.eat("->>");
        } else if parser.starts_with("->") {
            parser.eat("->");
        } else {
            return Ok(path);
        }

        let operand = parse_json_operand(parser)?;
        path.push(if is_double {
            JsonOperation::DoubleArrow(operand)
        } else {
            JsonOperation::Arrow(operand)
        });
    }
}

fn parse_json_operand(parser: &mut Parser<'_>) -> Result<JsonOperand, QpError> {
    if parser.peek() == Some('"') {
        return Ok(JsonOperand::Key(parser.parse_quoted()?));
    }

    // Index: optional sign followed by digits.
    let mut lookahead = *parser;
    let negative = lookahead.peek() == Some('-');
    if matches!(lookahead.peek(), Some('+') | Some('-')) {
        lookahead.bump();
    }
    let mut digits = String::new();
    while let Some(ch) = lookahead.peek() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            lookahead.bump();
        } else {
            break;
        }
    }
    if !digits.is_empty() {
        *parser = lookahead;
        let value: i64 = digits.parse().unwrap_or(0);
        return Ok(JsonOperand::Index(if negative { -value } else { value }));
    }

    // Key: read until a character that cannot be part of a key, then join
    // dash separated parts.
    let mut key = String::new();
    loop {
        let part = parser.take_until(|ch| matches!(ch, '(' | '-' | ':' | '.' | ',' | '>'));
        key.push_str(part);
        if parser.peek() == Some('-') && !parser.starts_with("->") {
            parser.bump();
            key.push('-');
            continue;
        }
        break;
    }
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err(QpError::new(
            "json path",
            parser.input(),
            "expecting a JSON key or index after '->'",
        ));
    }
    Ok(JsonOperand::Key(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::JsonOperand;

    #[test]
    fn parses_plain_field() {
        assert_eq!(parse_field_str("name").unwrap(), Field::new("name"));
    }

    #[test]
    fn parses_dashed_and_quoted_fields() {
        assert_eq!(parse_field_str("my-table").unwrap().name, "my-table");
        assert_eq!(
            parse_field_str("\"weird name\"").unwrap().name,
            "weird name"
        );
    }

    #[test]
    fn parses_json_paths() {
        let field = parse_field_str("data->foo->>-1").unwrap();
        assert_eq!(field.name, "data");
        assert_eq!(
            field.json_path,
            vec![
                JsonOperation::Arrow(JsonOperand::Key("foo".into())),
                JsonOperation::DoubleArrow(JsonOperand::Index(-1)),
            ]
        );
    }

    #[test]
    fn rejects_empty_field() {
        assert!(parse_field_str("").is_err());
    }
}
