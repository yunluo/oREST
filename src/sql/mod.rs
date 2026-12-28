//! SQL generation for the Oracle dialect.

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
