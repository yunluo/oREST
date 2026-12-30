//! `Prefer` header parsing, mirroring `PostgREST/ApiRequest/Preferences.hs`.
//!
//! Rules kept identical to PostgREST: multiple `Prefer` headers are merged,
//! values are comma separated, the first occurrence of a preference wins,
//! unknown preferences are collected and only rejected when
//! `handling=strict` is given (PGRST122).

use crate::error::ApiError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    MergeDuplicates,
    IgnoreDuplicates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Representation {
    Full,
    None,
    HeadersOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountKind {
    Exact,
    Planned,
    Estimated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transaction {
    Commit,
    Rollback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    ApplyDefaults,
    ApplyNulls,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handling {
    Strict,
    Lenient,
}

#[derive(Debug, Clone, Default)]
pub struct Preferences {
    pub resolution: Option<Resolution>,
    pub representation: Option<Representation>,
    pub count: Option<CountKind>,
    pub transaction: Option<Transaction>,
    pub missing: Option<Missing>,
    pub handling: Option<Handling>,
    pub timezone: Option<String>,
    pub max_affected: Option<u64>,
    pub invalid: Vec<String>,
}

impl Preferences {
    pub fn from_header_values(
        values: &[String],
        allow_tx: bool,
        allowed_counts: &[CountKind],
    ) -> Self {
        let tokens: Vec<String> = values
            .iter()
            .flat_map(|value| value.split(','))
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty())
            .collect();

        let mut prefs = Self::default();
        for token in &tokens {
            let lower = token.to_ascii_lowercase();
            if prefs.resolution.is_none() {
                match lower.as_str() {
                    "resolution=merge-duplicates" => {
                        prefs.resolution = Some(Resolution::MergeDuplicates);
                        continue;
                    }
                    "resolution=ignore-duplicates" => {
                        prefs.resolution = Some(Resolution::IgnoreDuplicates);
                        continue;
                    }
                    _ => {}
                }
            }
            if prefs.representation.is_none() {
                match lower.as_str() {
                    "return=representation" => {
                        prefs.representation = Some(Representation::Full);
                        continue;
                    }
                    "return=minimal" => {
                        prefs.representation = Some(Representation::None);
                        continue;
                    }
                    "return=headers-only" => {
                        prefs.representation = Some(Representation::HeadersOnly);
                        continue;
                    }
                    _ => {}
                }
            }
            if prefs.count.is_none() {
                let parsed = match lower.as_str() {
                    "count=exact" => Some(CountKind::Exact),
                    "count=planned" => Some(CountKind::Planned),
                    "count=estimated" => Some(CountKind::Estimated),
                    _ => None,
                };
                if let Some(kind) = parsed {
                    if allowed_counts.contains(&kind) {
                        prefs.count = Some(kind);
                        continue;
                    }
                }
            }
            if prefs.transaction.is_none() && allow_tx {
                match lower.as_str() {
                    "tx=commit" => {
                        prefs.transaction = Some(Transaction::Commit);
                        continue;
                    }
                    "tx=rollback" => {
                        prefs.transaction = Some(Transaction::Rollback);
                        continue;
                    }
                    _ => {}
                }
            }
            if prefs.missing.is_none() {
                match lower.as_str() {
                    "missing=default" => {
                        prefs.missing = Some(Missing::ApplyDefaults);
                        continue;
                    }
                    "missing=null" => {
                        prefs.missing = Some(Missing::ApplyNulls);
                        continue;
                    }
                    _ => {}
                }
            }
            if prefs.handling.is_none() {
                match lower.as_str() {
                    "handling=strict" => {
                        prefs.handling = Some(Handling::Strict);
                        continue;
                    }
                    "handling=lenient" => {
                        prefs.handling = Some(Handling::Lenient);
                        continue;
                    }
                    _ => {}
                }
            }
            if prefs.timezone.is_none() {
                if lower.starts_with("timezone=") {
                    prefs.timezone = Some(token["timezone=".len()..].trim().to_string());
                    continue;
                }
            }
            if prefs.max_affected.is_none() {
                if lower.starts_with("max-affected=") {
                    if let Ok(parsed) = token["max-affected=".len()..].trim().parse::<u64>() {
                        prefs.max_affected = Some(parsed);
                        continue;
                    }
                }
            }
            prefs.invalid.push(token.clone());
        }
        prefs
    }

    /// Unknown preferences are only an error in `handling=strict` mode.
    pub fn validate(&self) -> Result<(), ApiError> {
        if self.handling == Some(Handling::Strict) && !self.invalid.is_empty() {
            return Err(ApiError::new(
                axum::http::StatusCode::BAD_REQUEST,
                "PGRST122",
                "Invalid preferences given with handling=strict",
            )
            .with_details(format!("Invalid preferences: {}", self.invalid.join(", "))));
        }
        if self.timezone.as_ref().is_some_and(|tz| tz.len() > 24) {
            return Err(ApiError::new(
                axum::http::StatusCode::BAD_REQUEST,
                "PGRST129",
                format!(
                    "Invalid timezone value given in 'Prefer: timezone={}'",
                    self.timezone.as_deref().unwrap_or_default()
                ),
            )
            .with_details(
                "'Prefer: timezone' header value is not allowed to exceed 24 characters",
            ));
        }
        Ok(())
    }

    /// `Preference-Applied` response header value, in PostgREST's order.
    pub fn applied_header(&self) -> Option<String> {
        let mut applied: Vec<String> = Vec::new();
        if let Some(value) = self.resolution {
            applied.push(
                match value {
                    Resolution::MergeDuplicates => "resolution=merge-duplicates",
                    Resolution::IgnoreDuplicates => "resolution=ignore-duplicates",
                }
                .to_string(),
            );
        }
        if let Some(value) = self.missing {
            applied.push(
                match value {
                    Missing::ApplyDefaults => "missing=default",
                    Missing::ApplyNulls => "missing=null",
                }
                .to_string(),
            );
        }
        if let Some(value) = self.representation {
            applied.push(
                match value {
                    Representation::Full => "return=representation",
                    Representation::None => "return=minimal",
                    Representation::HeadersOnly => "return=headers-only",
                }
                .to_string(),
            );
        }
        if let Some(value) = self.count {
            applied.push(
                match value {
                    CountKind::Exact => "count=exact",
                    CountKind::Planned => "count=planned",
                    CountKind::Estimated => "count=estimated",
                }
                .to_string(),
            );
        }
        if let Some(value) = self.transaction {
            applied.push(
                match value {
                    Transaction::Commit => "tx=commit",
                    Transaction::Rollback => "tx=rollback",
                }
                .to_string(),
            );
        }
        if let Some(value) = self.handling {
            applied.push(
                match value {
                    Handling::Strict => "handling=strict",
                    Handling::Lenient => "handling=lenient",
                }
                .to_string(),
            );
        }
        if let Some(value) = &self.timezone {
            applied.push(format!("timezone={value}"));
        }
        if self.handling == Some(Handling::Strict) {
            if let Some(value) = self.max_affected {
                applied.push(format!("max-affected={value}"));
            }
        }
        if applied.is_empty() {
            None
        } else {
            Some(applied.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: &str) -> Preferences {
        Preferences::from_header_values(
            &[value.to_string()],
            true,
            &[CountKind::Exact, CountKind::Planned, CountKind::Estimated],
        )
    }

    #[test]
    fn parses_multiple_preferences_from_one_header() {
        let prefs =
            parse("resolution=ignore-duplicates, count=exact, timezone=UTC, max-affected=100");
        assert_eq!(prefs.resolution, Some(Resolution::IgnoreDuplicates));
        assert_eq!(prefs.count, Some(CountKind::Exact));
        assert_eq!(prefs.timezone.as_deref(), Some("UTC"));
        assert_eq!(prefs.max_affected, Some(100));
        assert!(prefs.invalid.is_empty());
    }

    #[test]
    fn first_preference_wins() {
        let prefs = parse("tx=commit, tx=rollback");
        assert_eq!(prefs.transaction, Some(Transaction::Commit));
    }

    #[test]
    fn unknown_preference_is_recorded_but_not_fatal() {
        let prefs = parse("return=representation, anything");
        assert_eq!(prefs.representation, Some(Representation::Full));
        assert_eq!(prefs.invalid, vec!["anything".to_string()]);
        assert!(prefs.validate().is_ok());
    }

    #[test]
    fn strict_handling_rejects_unknown_preferences() {
        let prefs = parse("handling=strict, anything");
        let err = prefs.validate().unwrap_err();
        assert_eq!(err.code, "PGRST122");
        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn preference_applied_follows_postgrest_order() {
        let prefs = parse("return=representation, count=exact, missing=default");
        assert_eq!(
            prefs.applied_header().as_deref(),
            Some("missing=default, return=representation, count=exact")
        );
    }

    #[test]
    fn timezone_length_is_validated() {
        let prefs = parse("timezone=012345678901234567890123456789");
        assert_eq!(prefs.validate().unwrap_err().code, "PGRST129");
    }

    #[test]
    fn preference_names_are_case_insensitive() {
        let prefs = parse("Timezone=UTC, Max-Affected=5");
        assert_eq!(prefs.timezone.as_deref(), Some("UTC"));
        assert_eq!(prefs.max_affected, Some(5));
        assert!(prefs.invalid.is_empty());
    }
}
