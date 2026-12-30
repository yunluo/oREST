//! Filter operators and their URL syntax (`?col=eq.value`, `?col=not.in.(1,2)`).

use super::parser::{Parser, QpError, echo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimpleOperator {
    Neq,
    Contains,
    Contained,
    Overlaps,
    StrictlyLeft,
    StrictlyRight,
    NotExtendsRight,
    NotExtendsLeft,
    Adjacent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantOperator {
    Eq,
    Gte,
    Gt,
    Lte,
    Lt,
    Like,
    ILike,
    Match,
    IMatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantifier {
    Any,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtsOperator {
    Fts,
    Plain,
    Phrase,
    Websearch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsValue {
    Null,
    NotNull,
    True,
    False,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Op(SimpleOperator, String),
    OpQuant(QuantOperator, Option<Quantifier>, String),
    In(Vec<String>),
    Is(IsValue),
    IsDistinctFrom(String),
    Fts(FtsOperator, Option<String>, String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpExpr {
    pub negate: bool,
    pub op: Operation,
}

pub fn parse_op_expr(input: &str) -> Result<OpExpr, QpError> {
    let mut parser = Parser::new(input);
    let negate = parser.eat("not.");
    let op = parse_operation(&mut parser)?;
    Ok(OpExpr { negate, op })
}

fn parse_operation(parser: &mut Parser<'_>) -> Result<Operation, QpError> {
    // The order below follows PostgREST's `pOperation`, which matters because
    // several operators share prefixes (`is`/`isdistinct`, `gt`/`gte`,
    // `fts`/`plfts`/...).
    if let Some(op) = parse_in(parser)? {
        return Ok(op);
    }
    if let Some(op) = parse_is(parser)? {
        return Ok(op);
    }
    if let Some(value) = parse_keyword_value(parser, "isdistinct") {
        return Ok(Operation::IsDistinctFrom(value?));
    }
    if let Some(op) = parse_fts(parser)? {
        return Ok(op);
    }
    if let Some(op) = parse_simple(parser)? {
        return Ok(op);
    }
    if let Some(op) = parse_quant(parser)? {
        return Ok(op);
    }
    Err(QpError {
        message: format!("failed to parse filter ({})", echo(parser.input())),
        details: QpError::unexpected(
            &parser
                .rest()
                .chars()
                .next()
                .map(String::from)
                .unwrap_or_default(),
            "operator (eq, gt, ...)",
        ),
    })
}

fn parse_in(parser: &mut Parser<'_>) -> Result<Option<Operation>, QpError> {
    if !(parser.starts_with("in") && parser.rest()[2..].starts_with('.')) {
        return Ok(None);
    }
    parser.eat("in");
    parser.eat_char('.');
    let list = parser.rest().to_string();
    let mut list_parser = Parser::new(&list);
    let values = parse_list(&mut list_parser)?;
    parser.restore(parser.input().len());
    Ok(Some(Operation::In(values)))
}

fn parse_list(parser: &mut Parser<'_>) -> Result<Vec<String>, QpError> {
    parser.skip_ws();
    if !parser.eat_char('(') {
        return Err(QpError {
            message: format!("failed to parse in list ({})", echo(parser.input())),
            details: "expecting \"(\"".to_string(),
        });
    }
    let mut values = Vec::new();
    parser.skip_ws();
    if parser.eat_char(')') {
        return Ok(values);
    }
    loop {
        parser.skip_ws();
        let value = if parser.peek() == Some('"') {
            parser.parse_quoted()?
        } else {
            parser.take_until(|ch| ch == ',' || ch == ')').to_string()
        };
        values.push(value);
        parser.skip_ws();
        if parser.eat_char(',') {
            continue;
        }
        if parser.eat_char(')') {
            return Ok(values);
        }
        return Err(QpError {
            message: format!("failed to parse in list ({})", echo(parser.input())),
            details: "expecting \",\" or \")\"".to_string(),
        });
    }
}

fn parse_is(parser: &mut Parser<'_>) -> Result<Option<Operation>, QpError> {
    if !(parser.starts_with("is") && parser.rest()[2..].starts_with('.')) {
        return Ok(None);
    }
    parser.eat("is");
    parser.eat_char('.');
    let value = parser.rest().trim().to_ascii_lowercase();
    let is_value = match value.as_str() {
        "null" => IsValue::Null,
        "not_null" => IsValue::NotNull,
        "true" => IsValue::True,
        "false" => IsValue::False,
        "unknown" => IsValue::Unknown,
        other => {
            return Err(QpError {
                message: format!("failed to parse filter ({})", echo(parser.input())),
                details: format!(
                    "unexpected \"{other}\" expecting isVal: (null, not_null, true, false, unknown)"
                ),
            });
        }
    };
    parser.restore(parser.input().len());
    Ok(Some(Operation::Is(is_value)))
}

fn parse_fts(parser: &mut Parser<'_>) -> Result<Option<Operation>, QpError> {
    for (token, op) in [
        ("fts", FtsOperator::Fts),
        ("plfts", FtsOperator::Plain),
        ("phfts", FtsOperator::Phrase),
        ("wfts", FtsOperator::Websearch),
    ] {
        if !parser.starts_with(token) {
            continue;
        }
        let after = &parser.rest()[token.len()..];
        if !(after.starts_with('.') || after.starts_with('(')) {
            continue;
        }
        parser.eat(token);
        let mut language = None;
        if parser.peek() == Some('(') {
            parser.bump();
            let lang = parser.take_until(|ch| ch == ')').trim().to_string();
            parser.eat_char(')');
            if !lang.is_empty() {
                language = Some(lang);
            }
        }
        if !parser.eat_char('.') {
            return Err(QpError {
                message: format!("failed to parse filter ({})", echo(parser.input())),
                details: "expecting delimiter (.)".to_string(),
            });
        }
        let value = parser.rest().to_string();
        parser.restore(parser.input().len());
        return Ok(Some(Operation::Fts(op, language, value)));
    }
    Ok(None)
}

fn parse_simple(parser: &mut Parser<'_>) -> Result<Option<Operation>, QpError> {
    for (token, op) in [
        ("neq", SimpleOperator::Neq),
        ("cs", SimpleOperator::Contains),
        ("cd", SimpleOperator::Contained),
        ("ov", SimpleOperator::Overlaps),
        ("sl", SimpleOperator::StrictlyLeft),
        ("sr", SimpleOperator::StrictlyRight),
        ("nxr", SimpleOperator::NotExtendsRight),
        ("nxl", SimpleOperator::NotExtendsLeft),
        ("adj", SimpleOperator::Adjacent),
    ] {
        if let Some(value) = parse_keyword_value(parser, token) {
            return Ok(Some(Operation::Op(op, value?)));
        }
    }
    Ok(None)
}

fn parse_quant(parser: &mut Parser<'_>) -> Result<Option<Operation>, QpError> {
    for (token, op) in [
        ("eq", QuantOperator::Eq),
        ("gte", QuantOperator::Gte),
        ("gt", QuantOperator::Gt),
        ("lte", QuantOperator::Lte),
        ("lt", QuantOperator::Lt),
        ("like", QuantOperator::Like),
        ("ilike", QuantOperator::ILike),
        ("match", QuantOperator::Match),
        ("imatch", QuantOperator::IMatch),
    ] {
        if !parser.starts_with(token) {
            continue;
        }
        let after = &parser.rest()[token.len()..];
        if !(after.starts_with('.') || after.starts_with('(')) {
            continue;
        }
        parser.eat(token);
        let mut quantifier = None;
        if parser.peek() == Some('(') {
            parser.bump();
            let inner = parser
                .take_until(|ch| ch == ')')
                .trim()
                .to_ascii_lowercase();
            parser.eat_char(')');
            quantifier = match inner.as_str() {
                "any" => Some(Quantifier::Any),
                "all" => Some(Quantifier::All),
                _ => {
                    return Err(QpError {
                        message: format!("failed to parse filter ({})", echo(parser.input())),
                        details: "expecting \"any\" or \"all\"".to_string(),
                    });
                }
            };
        }
        if !parser.eat_char('.') {
            return Err(QpError {
                message: format!("failed to parse filter ({})", echo(parser.input())),
                details: "expecting delimiter (.)".to_string(),
            });
        }
        let value = parser.rest().to_string();
        parser.restore(parser.input().len());
        return Ok(Some(Operation::OpQuant(op, quantifier, value)));
    }
    Ok(None)
}

/// Matches `token.` and returns the raw value that follows.
fn parse_keyword_value(parser: &mut Parser<'_>, token: &str) -> Option<Result<String, QpError>> {
    if !parser.starts_with(token) {
        return None;
    }
    if !parser.rest()[token.len()..].starts_with('.') {
        return None;
    }
    parser.eat(token);
    if !parser.eat_char('.') {
        return Some(Err(QpError {
            message: format!("failed to parse filter ({})", echo(parser.input())),
            details: "expecting delimiter (.)".to_string(),
        }));
    }
    let value = parser.rest().to_string();
    parser.restore(parser.input().len());
    Some(Ok(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quant_operators() {
        assert_eq!(
            parse_op_expr("eq.1").unwrap(),
            OpExpr {
                negate: false,
                op: Operation::OpQuant(QuantOperator::Eq, None, "1".into())
            }
        );
        assert_eq!(
            parse_op_expr("gte.2020-01-01").unwrap().op,
            Operation::OpQuant(QuantOperator::Gte, None, "2020-01-01".into())
        );
    }

    #[test]
    fn prefers_longest_operator() {
        assert_eq!(
            parse_op_expr("gt.1").unwrap().op,
            Operation::OpQuant(QuantOperator::Gt, None, "1".into())
        );
        assert_eq!(
            parse_op_expr("gte.1").unwrap().op,
            Operation::OpQuant(QuantOperator::Gte, None, "1".into())
        );
    }

    #[test]
    fn parses_negation() {
        let parsed = parse_op_expr("not.eq.1").unwrap();
        assert!(parsed.negate);
        assert_eq!(
            parsed.op,
            Operation::OpQuant(QuantOperator::Eq, None, "1".into())
        );
    }

    #[test]
    fn parses_quantifiers() {
        assert_eq!(
            parse_op_expr("eq(any).x").unwrap().op,
            Operation::OpQuant(QuantOperator::Eq, Some(Quantifier::Any), "x".into())
        );
        assert_eq!(
            parse_op_expr("eq(all).x").unwrap().op,
            Operation::OpQuant(QuantOperator::Eq, Some(Quantifier::All), "x".into())
        );
    }

    #[test]
    fn parses_is_values() {
        assert_eq!(
            parse_op_expr("is.null").unwrap().op,
            Operation::Is(IsValue::Null)
        );
        assert_eq!(
            parse_op_expr("is.not_null").unwrap().op,
            Operation::Is(IsValue::NotNull)
        );
        assert_eq!(
            parse_op_expr("is.TRUE").unwrap().op,
            Operation::Is(IsValue::True)
        );
    }

    #[test]
    fn parses_is_distinct_from() {
        assert_eq!(
            parse_op_expr("isdistinct.5").unwrap().op,
            Operation::IsDistinctFrom("5".into())
        );
    }

    #[test]
    fn parses_in_lists() {
        assert_eq!(
            parse_op_expr("in.(1,2,3)").unwrap().op,
            Operation::In(vec!["1".into(), "2".into(), "3".into()])
        );
        assert_eq!(
            parse_op_expr(r#"in.("a,b",c)"#).unwrap().op,
            Operation::In(vec!["a,b".into(), "c".into()])
        );
        assert_eq!(parse_op_expr("in.()").unwrap().op, Operation::In(vec![]));
    }

    #[test]
    fn parses_simple_operators() {
        for (token, expected) in [
            ("neq", SimpleOperator::Neq),
            ("cs", SimpleOperator::Contains),
            ("cd", SimpleOperator::Contained),
            ("ov", SimpleOperator::Overlaps),
            ("sl", SimpleOperator::StrictlyLeft),
            ("sr", SimpleOperator::StrictlyRight),
            ("nxr", SimpleOperator::NotExtendsRight),
            ("nxl", SimpleOperator::NotExtendsLeft),
            ("adj", SimpleOperator::Adjacent),
        ] {
            let input = format!("{token}.value");
            assert_eq!(
                parse_op_expr(&input).unwrap().op,
                Operation::Op(expected, "value".into()),
                "operator {token}"
            );
        }
    }

    #[test]
    fn parses_fts_variants() {
        assert_eq!(
            parse_op_expr("fts(english).cat").unwrap().op,
            Operation::Fts(FtsOperator::Fts, Some("english".into()), "cat".into())
        );
        assert_eq!(
            parse_op_expr("plfts.cat dog").unwrap().op,
            Operation::Fts(FtsOperator::Plain, None, "cat dog".into())
        );
    }

    #[test]
    fn rejects_unknown_operator() {
        let err = parse_op_expr("nope.1").unwrap_err();
        assert!(err.details.contains("operator"));
    }

    #[test]
    fn values_keep_reserved_characters() {
        assert_eq!(
            parse_op_expr("eq.a,b(c)").unwrap().op,
            Operation::OpQuant(QuantOperator::Eq, None, "a,b(c)".into())
        );
    }
}
