//! Minimal cursor used by the hand-written query string parsers.
//!
//! Using a cursor (instead of a combinator library) keeps the error messages
//! close to the ones Parsec produces in PostgREST and makes backtracking
//! explicit through `pos`/`restore`.

/// Upper bound for the input echoed inside parse-error messages, so a huge
/// query string cannot be amplified into responses and logs (PGRST100 bodies).
pub const MAX_ECHO: usize = 100;

/// The input fragment an error message may echo, truncated at a character
/// boundary with an ellipsis marker when longer than [`MAX_ECHO`].
pub fn echo(input: &str) -> String {
    let mut end = MAX_ECHO.min(input.len());
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    if end < input.len() {
        format!("{}…", &input[..end])
    } else {
        input.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QpError {
    pub message: String,
    pub details: String,
}

impl QpError {
    pub fn new(context: &str, input: &str, details: impl Into<String>) -> Self {
        Self {
            message: format!("failed to parse {context} ({})", echo(input)),
            details: details.into(),
        }
    }

    pub fn unexpected(what: &str, expected: &str) -> String {
        format!("unexpected \"{what}\" expecting {expected}")
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Parser<'a> {
    input: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    pub fn new(input: &'a str) -> Self {
        Self { input, pos: 0 }
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn restore(&mut self, pos: usize) {
        self.pos = pos;
    }

    pub fn input(&self) -> &'a str {
        self.input
    }

    pub fn is_eof(&self) -> bool {
        self.pos >= self.input.len()
    }

    pub fn rest(&self) -> &'a str {
        &self.input[self.pos.min(self.input.len())..]
    }

    pub fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    pub fn peek_at(&self, offset: usize) -> Option<char> {
        self.rest().chars().nth(offset)
    }

    pub fn starts_with(&self, needle: &str) -> bool {
        self.rest().starts_with(needle)
    }

    pub fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    pub fn eat_char(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += expected.len_utf8();
            true
        } else {
            false
        }
    }

    pub fn eat(&mut self, needle: &str) -> bool {
        if self.starts_with(needle) {
            self.pos += needle.len();
            true
        } else {
            false
        }
    }

    pub fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ') | Some('\t')) {
            self.pos += 1;
        }
    }

    /// Reads characters until `stop` returns true, without consuming the stop
    /// character.
    pub fn take_until<F: Fn(char) -> bool>(&mut self, stop: F) -> &'a str {
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if stop(ch) {
                break;
            }
            self.pos += ch.len_utf8();
        }
        &self.input[start..self.pos]
    }

    /// Reads a double-quoted value, honouring backslash escapes exactly like
    /// PostgREST's `pQuotedValue`.
    pub fn parse_quoted(&mut self) -> Result<String, QpError> {
        if !self.eat_char('"') {
            return Err(QpError {
                message: "expected a quoted value".to_string(),
                details: QpError::unexpected(
                    &self.rest().chars().take(1).collect::<String>(),
                    "\"",
                ),
            });
        }
        let mut value = String::new();
        loop {
            match self.bump() {
                None => {
                    return Err(QpError {
                        message: "unterminated quoted value".to_string(),
                        details: "expecting closing '\"'".to_string(),
                    });
                }
                Some('"') => return Ok(value),
                Some('\\') => {
                    if let Some(escaped) = self.bump() {
                        value.push(escaped);
                    }
                }
                Some(ch) => value.push(ch),
            }
        }
    }
}

/// Splits a comma separated list, keeping double-quoted sections intact.
pub fn split_csv(input: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            '\\' if in_quotes => {
                current.push(ch);
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ',' if !in_quotes => {
                items.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() || !items.is_empty() {
        items.push(current.trim().to_string());
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_values_honour_escapes() {
        let mut parser = Parser::new(r#""a\"b""#);
        assert_eq!(parser.parse_quoted().unwrap(), "a\"b");
    }

    #[test]
    fn take_until_stops_before_delimiter() {
        let mut parser = Parser::new("abc,def");
        assert_eq!(parser.take_until(|c| c == ','), "abc");
        assert_eq!(parser.peek(), Some(','));
    }

    #[test]
    fn csv_split_respects_quotes() {
        assert_eq!(
            split_csv(r#"id,"a,b",name"#),
            vec!["id".to_string(), "\"a,b\"".to_string(), "name".to_string()]
        );
    }

    #[test]
    fn echo_truncates_long_input_at_a_character_boundary() {
        let short = "id.eq.1";
        assert_eq!(echo(short), short);
        let long = "x".repeat(MAX_ECHO + 50);
        let echoed = echo(&long);
        assert_eq!(echoed.chars().count(), MAX_ECHO + 1);
        assert!(echoed.ends_with('…'));
        // Multi-byte input is truncated on a character boundary, not mid-codepoint:
        // 100 bytes fit 33 three-byte characters, then the ellipsis.
        let unicode = "漢字".repeat(MAX_ECHO);
        assert_eq!(echo(&unicode).chars().count(), MAX_ECHO / 3 + 1);
    }
}
