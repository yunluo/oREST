//! SQL generation for the Oracle dialect.

use std::fmt::Write as _;

use crate::error::ApiError;

pub mod ident;
pub mod read;
pub mod rpc;
pub mod write;

pub use read::build_read;

/// Value bound to a SQL statement placeholder.
#[derive(Debug, Clone, PartialEq)]
pub enum BindValue {
    Null,
    Text(String),
    Number(String),
    Bool(bool),
    Bytes(Vec<u8>),
}

impl BindValue {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }

    pub fn number(value: impl Into<String>) -> Self {
        Self::Number(value.into())
    }

    /// JSON value to bind: numbers keep their textual form (no precision loss),
    /// objects and arrays are bound as JSON text so Oracle can cast them.
    pub fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(flag) => Self::Bool(*flag),
            serde_json::Value::Number(number) => Self::Number(number.to_string()),
            serde_json::Value::String(text) => Self::Text(text.clone()),
            other => Self::Text(other.to_string()),
        }
    }
}

/// A statement plus its positional binds (`:1`, `:2`, ...).
#[derive(Debug, Clone, PartialEq)]
pub struct SqlQuery {
    pub sql: String,
    pub binds: Vec<BindValue>,
    /// Set when the server predates `JSON_OBJECT` (Oracle < 12.2): the
    /// statement selects plain columns and the fetch layer assembles the JSON
    /// document itself, instead of reading a `pgrst_json` column.
    pub assembly: Option<RowAssembly>,
}

impl SqlQuery {
    pub fn plain(sql: impl Into<String>, binds: Vec<BindValue>) -> Self {
        Self {
            sql: sql.into(),
            binds,
            assembly: None,
        }
    }
}

/// How the fetch layer turns plain columns into one JSON document per row.
#[derive(Debug, Clone, PartialEq)]
pub struct RowAssembly {
    /// Output columns of the statement, in select order.
    pub keys: Vec<(String, JsonKind)>,
    /// Whether `pgrst_total` is also selected (the `Prefer: count` total).
    pub total: bool,
    /// `ABSENT ON NULL` equivalent: drop keys whose value is `NULL`.
    pub nulls_stripped: bool,
}

/// How one assembled value is quoted in the JSON document.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JsonKind {
    /// A string: escaped and quoted.
    Text,
    /// A number: emitted verbatim (Oracle's NUMBER-to-text form is valid JSON).
    Number,
}

/// Assembles one row of plain values into the JSON document the fetch layer
/// would otherwise have read from a `pgrst_json` column.
///
/// The document is built as text (not through `serde_json::Value`) so NUMBER
/// values keep their exact Oracle digits instead of passing through `f64`.
pub fn assemble_row(assembly: &RowAssembly, values: &[Option<String>]) -> Result<String, ApiError> {
    if values.len() < assembly.keys.len() {
        return Err(ApiError::from_db(
            None,
            format!(
                "the statement returned {} of {} expected columns",
                values.len(),
                assembly.keys.len()
            ),
            None,
        ));
    }
    let mut document = String::with_capacity(64);
    document.push('{');
    let mut first = true;
    for (index, (key, kind)) in assembly.keys.iter().enumerate() {
        let rendered = match values[index].as_deref() {
            None => {
                if assembly.nulls_stripped {
                    continue;
                }
                "null".to_string()
            }
            Some(value) => match kind {
                JsonKind::Number if value.bytes().all(|byte| byte.is_ascii_digit()) => {
                    value.to_string()
                }
                // A signed or fractional number is emitted as-is when it
                // parses to a finite value; `NaN`/`inf` (which BINARY_FLOAT
                // columns can hold) and anything else stays a string, so the
                // document stays valid JSON.
                JsonKind::Number if value.parse::<f64>().is_ok_and(|number| number.is_finite()) => {
                    value.to_string()
                }
                _ => quote_json(value),
            },
        };
        if !first {
            document.push(',');
        }
        first = false;
        let _ = write!(document, "{}:{}", quote_json(key), rendered);
    }
    document.push('}');
    Ok(document)
}

/// JSON string literal, including the surrounding quotes.
fn quote_json(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quote_json_into(value, &mut quoted);
    quoted
}

fn quote_json_into(value: &str, out: &mut String) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", character as u32);
            }
            character => out.push(character),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assembly(keys: &[(&str, JsonKind)], nulls_stripped: bool) -> RowAssembly {
        RowAssembly {
            keys: keys
                .iter()
                .map(|(key, kind)| (key.to_string(), *kind))
                .collect(),
            total: false,
            nulls_stripped,
        }
    }

    #[test]
    fn assembles_numbers_bare_and_escapes_strings() {
        let assembly = assembly(&[("ID", JsonKind::Number), ("NAME", JsonKind::Text)], false);
        let row = assemble_row(
            &assembly,
            &[Some("42".to_string()), Some("a\"b\\c\nd".to_string())],
        )
        .unwrap();
        assert_eq!(row, r#"{"ID":42,"NAME":"a\"b\\c\nd"}"#);

        // A NUMBER value that is not numeric text stays a string, so the
        // document is always valid JSON.
        let row = assemble_row(&assembly, &[Some("true".to_string()), None]).unwrap();
        assert_eq!(row, r#"{"ID":"true","NAME":null}"#);
        let row = assemble_row(&assembly, &[Some("NaN".to_string()), None]).unwrap();
        assert_eq!(row, r#"{"ID":"NaN","NAME":null}"#);
    }

    #[test]
    fn null_keys_are_dropped_or_kept_as_configured() {
        let assembly = assembly(&[("A", JsonKind::Text), ("B", JsonKind::Number)], true);
        let row = assemble_row(&assembly, &[None, Some("1".to_string())]).unwrap();
        assert_eq!(row, r#"{"B":1}"#);
    }

    #[test]
    fn control_characters_become_unicode_escapes() {
        let assembly = assembly(&[("S", JsonKind::Text)], false);
        let row = assemble_row(&assembly, &[Some("\u{1}".to_string())]).unwrap();
        assert_eq!(row, "{\"S\":\"\\u0001\"}");
    }

    #[test]
    fn a_short_row_is_an_error() {
        let assembly = assembly(&[("A", JsonKind::Text), ("B", JsonKind::Text)], false);
        assert!(assemble_row(&assembly, &[Some("x".to_string())]).is_err());
    }
}

/// Oracle raises `ORA-01795` for more than 1000 expressions in an `IN` list,
/// which `?id=in.(...)` and the `ROWID` round trips of the write path can easily
/// exceed.
pub const MAX_IN_LIST: usize = 1000;

/// Renders `expr IN (...)` with the values bound through `bind`, splitting into
/// `OR`ed chunks when the list is longer than [`MAX_IN_LIST`].
pub fn in_list(
    expr: &str,
    values: &[BindValue],
    bind: &mut impl FnMut(BindValue) -> String,
) -> String {
    let mut chunks = Vec::new();
    for chunk in values.chunks(MAX_IN_LIST) {
        let placeholders: Vec<String> = chunk.iter().cloned().map(|value| bind(value)).collect();
        chunks.push(format!("{expr} IN ({})", placeholders.join(", ")));
    }
    match chunks.len() {
        0 => "1 = 0".to_string(),
        1 => chunks.remove(0),
        _ => format!("({})", chunks.join(" OR ")),
    }
}
