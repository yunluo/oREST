//! Media types and content negotiation.
//!
//! Mirrors `PostgREST/MediaType.hs`: the same MIME strings, the same vendored
//! types and the same rule that `application/vnd.pgrst.array+json` without
//! `nulls=stripped` degrades to plain `application/json`.

use crate::error::ApiError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanFormat {
    Json,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanOption {
    Analyze,
    Verbose,
    Settings,
    Buffers,
    Wal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaType {
    ApplicationJson,
    GeoJson,
    TextCsv,
    TextPlain,
    TextXml,
    OpenApi,
    UrlEncoded,
    OctetStream,
    Any,
    Other(String),
    VndArrayJsonStrip,
    VndSingularJson {
        nulls_stripped: bool,
    },
    VndPlan {
        inner: Box<MediaType>,
        format: PlanFormat,
        options: Vec<PlanOption>,
    },
}

impl MediaType {
    pub fn decode(value: &str) -> Self {
        let mut parts = value.split(';');
        let mime = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let params: Vec<String> = parts.map(|p| p.trim().to_ascii_lowercase()).collect();
        let has_param = |needle: &str| params.iter().any(|p| p == needle);

        match mime.as_str() {
            "application/json" => Self::ApplicationJson,
            "application/geo+json" => Self::GeoJson,
            "text/csv" => Self::TextCsv,
            "text/plain" => Self::TextPlain,
            "text/xml" => Self::TextXml,
            "application/openapi+json" | "application/openapi+json; charset=utf-8" => Self::OpenApi,
            "application/x-www-form-urlencoded" => Self::UrlEncoded,
            "application/octet-stream" => Self::OctetStream,
            "*/*" => Self::Any,
            "application/vnd.pgrst.array+json" => {
                if has_param("nulls=stripped") {
                    Self::VndArrayJsonStrip
                } else {
                    Self::ApplicationJson
                }
            }
            "application/vnd.pgrst.object+json" => Self::VndSingularJson {
                nulls_stripped: has_param("nulls=stripped"),
            },
            "application/vnd.pgrst.plan"
            | "application/vnd.pgrst.plan+json"
            | "application/vnd.pgrst.plan+text" => {
                let format = if mime.ends_with("+text") {
                    PlanFormat::Text
                } else if mime.ends_with("+json") {
                    PlanFormat::Json
                } else {
                    PlanFormat::Text
                };
                let inner = params
                    .iter()
                    .find_map(|p| p.strip_prefix("for="))
                    .map(|p| Box::new(Self::decode(p.trim_matches('"'))))
                    .unwrap_or(Box::new(Self::ApplicationJson));
                let options = params
                    .iter()
                    .find_map(|p| p.strip_prefix("options="))
                    .map(|p| {
                        p.split('|')
                            .filter_map(|opt| match opt.trim_matches('"') {
                                "analyze" => Some(PlanOption::Analyze),
                                "verbose" => Some(PlanOption::Verbose),
                                "settings" => Some(PlanOption::Settings),
                                "buffers" => Some(PlanOption::Buffers),
                                "wal" => Some(PlanOption::Wal),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Self::VndPlan {
                    inner,
                    format,
                    options,
                }
            }
            other => Self::Other(other.to_string()),
        }
    }

    pub fn to_mime(&self) -> String {
        match self {
            Self::ApplicationJson => "application/json".to_string(),
            Self::GeoJson => "application/geo+json".to_string(),
            Self::TextCsv => "text/csv".to_string(),
            Self::TextPlain => "text/plain".to_string(),
            Self::TextXml => "text/xml".to_string(),
            Self::OpenApi => "application/openapi+json".to_string(),
            Self::UrlEncoded => "application/x-www-form-urlencoded".to_string(),
            Self::OctetStream => "application/octet-stream".to_string(),
            Self::Any => "*/*".to_string(),
            Self::Other(value) => value.clone(),
            Self::VndArrayJsonStrip => {
                "application/vnd.pgrst.array+json;nulls=stripped".to_string()
            }
            Self::VndSingularJson {
                nulls_stripped: true,
            } => "application/vnd.pgrst.object+json;nulls=stripped".to_string(),
            Self::VndSingularJson {
                nulls_stripped: false,
            } => "application/vnd.pgrst.object+json".to_string(),
            Self::VndPlan {
                inner,
                format,
                options,
            } => {
                let format = match format {
                    PlanFormat::Json => "json",
                    PlanFormat::Text => "text",
                };
                let mut value = format!(
                    "application/vnd.pgrst.plan+{format}; for=\"{}\"",
                    inner.to_mime()
                );
                if !options.is_empty() {
                    let opts: Vec<&str> = options
                        .iter()
                        .map(|o| match o {
                            PlanOption::Analyze => "analyze",
                            PlanOption::Verbose => "verbose",
                            PlanOption::Settings => "settings",
                            PlanOption::Buffers => "buffers",
                            PlanOption::Wal => "wal",
                        })
                        .collect();
                    value.push_str(&format!("; options={}", opts.join("|")));
                }
                value
            }
        }
    }

    pub fn content_type(&self) -> String {
        match self {
            Self::OctetStream | Self::Other(_) => self.to_mime(),
            _ => format!("{}; charset=utf-8", self.to_mime()),
        }
    }

    pub fn is_singular(&self) -> bool {
        matches!(self, Self::VndSingularJson { .. })
    }

    pub fn nulls_stripped(&self) -> bool {
        matches!(
            self,
            Self::VndSingularJson {
                nulls_stripped: true
            } | Self::VndArrayJsonStrip
        )
    }
}

/// Best match of an `Accept` header against the media types a resource can
/// produce. `None` means "no header", which is treated as `*/*`.
pub fn negotiate(accept: Option<&str>, producible: &[MediaType]) -> Result<MediaType, ApiError> {
    let Some(accept) = accept else {
        return producible
            .first()
            .cloned()
            .ok_or_else(|| ApiError::media_type_error(&[]));
    };

    let mut candidates: Vec<(f32, usize, MediaType)> = Vec::new();
    for (order, raw) in accept.split(',').enumerate() {
        let mut parts = raw.split(';');
        let mime = parts.next().unwrap_or_default().trim();
        let mut quality = 1.0;
        // Parameters other than `q` belong to the media type: `;nulls=stripped`
        // decides between two different media types, so it has to survive into
        // `decode`.
        let mut parameters: Vec<String> = Vec::new();
        for parameter in parts {
            let parameter = parameter.trim();
            if parameter.is_empty() {
                continue;
            }
            match parameter.split_once('=') {
                Some((name, value)) if name.trim().eq_ignore_ascii_case("q") => {
                    quality = value.trim().parse::<f32>().unwrap_or(1.0);
                }
                _ => parameters.push(parameter.to_string()),
            }
        }
        if quality <= 0.0 {
            continue;
        }
        let value = if parameters.is_empty() {
            mime.to_string()
        } else {
            format!("{mime};{}", parameters.join(";"))
        };
        candidates.push((quality, order, MediaType::decode(&value)));
    }
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));

    for (_, _, wanted) in candidates {
        if wanted == MediaType::Any {
            if let Some(first) = producible.first() {
                return Ok(first.clone());
            }
            continue;
        }
        // The vendored types carry parameters, so they are handled directly
        // instead of being looked up in the producible list (PostgREST treats
        // them as media handlers, not as content types).
        if matches!(
            wanted,
            MediaType::VndSingularJson { .. } | MediaType::VndArrayJsonStrip
        ) {
            return Ok(wanted);
        }
        if let Some(found) = producible.iter().find(|mt| **mt == wanted) {
            return Ok(found.clone());
        }
        // `application/json` also satisfies the vendored array type and the
        // other way around, like PostgREST does.
        let equivalent = match wanted {
            MediaType::ApplicationJson => producible
                .iter()
                .find(|mt| matches!(mt, MediaType::VndArrayJsonStrip)),
            MediaType::VndArrayJsonStrip => producible
                .iter()
                .find(|mt| matches!(mt, MediaType::ApplicationJson)),
            _ => None,
        };
        if let Some(found) = equivalent {
            return Ok(found.clone());
        }
    }

    Err(ApiError::media_type_error(
        &producible.iter().map(|mt| mt.to_mime()).collect::<Vec<_>>(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_plain_json() {
        assert_eq!(
            MediaType::decode("application/json"),
            MediaType::ApplicationJson
        );
    }

    #[test]
    fn decodes_vendored_types() {
        assert!(MediaType::decode("application/vnd.pgrst.object+json").is_singular());
        assert!(
            MediaType::decode("application/vnd.pgrst.object+json;nulls=stripped").nulls_stripped()
        );
        assert_eq!(
            MediaType::decode("application/vnd.pgrst.array+json"),
            MediaType::ApplicationJson
        );
        assert_eq!(
            MediaType::decode("application/vnd.pgrst.array+json;nulls=stripped"),
            MediaType::VndArrayJsonStrip
        );
    }

    #[test]
    fn decodes_case_insensitively() {
        assert!(MediaType::decode("ApplicatIon/vnd.PgRsT.object+json").is_singular());
    }

    #[test]
    fn decodes_plan_type() {
        let decoded = MediaType::decode("application/vnd.pgrst.plan+json;for=\"text/csv\"");
        match decoded {
            MediaType::VndPlan { inner, format, .. } => {
                assert_eq!(*inner, MediaType::TextCsv);
                assert_eq!(format, PlanFormat::Json);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn negotiates_highest_quality_match() {
        let producible = vec![MediaType::ApplicationJson, MediaType::TextCsv];
        let chosen =
            negotiate(Some("text/csv;q=0.9, application/json;q=0.2"), &producible).unwrap();
        assert_eq!(chosen, MediaType::TextCsv);
    }

    #[test]
    fn negotiation_keeps_the_media_type_parameters() {
        // `;nulls=stripped` is part of the media type, so dropping it during
        // negotiation silently disabled `ABSENT ON NULL`.
        let producible = vec![
            MediaType::ApplicationJson,
            MediaType::VndSingularJson {
                nulls_stripped: false,
            },
            MediaType::VndArrayJsonStrip,
        ];
        let chosen = negotiate(
            Some("application/vnd.pgrst.object+json;nulls=stripped"),
            &producible,
        )
        .unwrap();
        assert!(chosen.is_singular());
        assert!(chosen.nulls_stripped());

        let chosen = negotiate(
            Some("application/vnd.pgrst.array+json; nulls=stripped"),
            &producible,
        )
        .unwrap();
        assert_eq!(chosen, MediaType::VndArrayJsonStrip);
        assert!(chosen.nulls_stripped());

        let chosen = negotiate(Some("application/vnd.pgrst.object+json"), &producible).unwrap();
        assert!(!chosen.nulls_stripped());
    }

    #[test]
    fn wildcard_accept_uses_first_producible() {
        let producible = vec![MediaType::ApplicationJson];
        assert_eq!(
            negotiate(Some("*/*"), &producible).unwrap(),
            MediaType::ApplicationJson
        );
    }

    #[test]
    fn unacceptable_media_type_reports_candidates() {
        let producible = vec![MediaType::ApplicationJson];
        let err = negotiate(Some("text/xml"), &producible).unwrap_err();
        assert_eq!(err.code, "PGRST107");
    }

    #[test]
    fn content_type_adds_charset() {
        assert_eq!(
            MediaType::ApplicationJson.content_type(),
            "application/json; charset=utf-8"
        );
        assert_eq!(
            MediaType::OctetStream.content_type(),
            "application/octet-stream"
        );
    }
}
