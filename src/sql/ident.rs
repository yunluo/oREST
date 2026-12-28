//! Oracle identifier handling.
//!
//! Oracle folds unquoted identifiers to uppercase and stores quoted ones
//! verbatim, so every identifier coming from the schema cache is quoted and
//! escaped. The schema cache always keeps the data dictionary spelling, which
//! makes this safe for lowercase and mixed-case objects.

pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote(schema), quote(name))
}

/// A name that can be used unquoted (all uppercase, starts with a letter).
pub fn is_simple(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_uppercase() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || matches!(ch, '_' | '$' | '#'))
}

/// Restricts type names used in `CAST(...)` to a safe character set.
pub fn sanitize_type_name(name: &str) -> Option<String> {
    let cleaned = name.trim();
    if cleaned.is_empty() {
        return None;
    }
    let allowed = cleaned
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | ' ' | '(' | ')' | ',' | '.'));
    if allowed {
        Some(cleaned.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_and_escapes() {
        assert_eq!(quote("TODOS"), "\"TODOS\"");
        assert_eq!(quote("weird\"name"), "\"weird\"\"name\"");
        assert_eq!(qualified("API", "TODOS"), "\"API\".\"TODOS\"");
    }

    #[test]
    fn detects_simple_names() {
        assert!(is_simple("TODOS_1"));
        assert!(!is_simple("Todos"));
        assert!(!is_simple("1TODOS"));
    }

    #[test]
    fn sanitizes_type_names() {
        assert_eq!(
            sanitize_type_name("NUMBER(10,2)").as_deref(),
            Some("NUMBER(10,2)")
        );
        assert!(sanitize_type_name("NUMBER; DROP TABLE x").is_none());
    }
}
