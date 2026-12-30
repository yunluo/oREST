//! `limit`/`offset` query parameters and the `Range` header.
//!
//! PostgREST accepts both and intersects them; `limit`/`offset` win when both
//! are present. Out of range values produce 416 with PGRST103.

use crate::error::ApiError;
use axum::http::StatusCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeQuery {
    pub offset: u64,
    /// `None` means "no upper bound".
    pub limit: Option<u64>,
}

impl Default for RangeQuery {
    fn default() -> Self {
        Self::all()
    }
}

impl RangeQuery {
    pub const fn all() -> Self {
        Self {
            offset: 0,
            limit: None,
        }
    }

    pub fn from_params(
        limit: Option<&str>,
        offset: Option<&str>,
    ) -> Result<Option<Self>, ApiError> {
        if limit.is_none() && offset.is_none() {
            return Ok(None);
        }

        let offset = match offset {
            Some(raw) => parse_u64("offset", raw)?,
            None => 0,
        };
        let limit = match limit {
            Some(raw) => Some(parse_u64("limit", raw)?),
            None => None,
        };
        Ok(Some(Self { offset, limit }))
    }

    /// Parses `Range: 0-9`, `Range: items=0-9`, `Range: 5-` or `Range: -5`.
    pub fn from_header(value: &str) -> Result<Option<Self>, ApiError> {
        let value = value.trim();
        // PostgREST also accepts the bounds without a unit.
        let bounds = match value.split_once('=') {
            Some((unit, bounds)) => {
                if !unit.trim().eq_ignore_ascii_case("items") {
                    return Ok(None);
                }
                bounds.trim()
            }
            None => value,
        };
        let Some((lower, upper)) = bounds.split_once('-') else {
            return Err(ApiError::invalid_range(
                "The Range header must look like 'Range: <unit>=<from>-<to>'",
            ));
        };

        let lower = lower.trim();
        let upper = upper.trim();

        // `-N` means "the last N items"; PostgREST does not support it either,
        // an unsatisfiable range is reported instead.
        if lower.is_empty() && !upper.is_empty() {
            return Err(ApiError::invalid_range(
                "The lower boundary must be lower than or equal to the upper boundary in the Range header.",
            ));
        }
        let offset = if lower.is_empty() {
            0
        } else {
            parse_u64("Range lower bound", lower)?
        };
        let upper = if upper.is_empty() {
            None
        } else {
            Some(parse_u64("Range upper bound", upper)?)
        };
        let limit = match upper {
            None => None,
            Some(upper) if upper < offset => {
                return Err(ApiError::invalid_range(
                    "The lower boundary must be lower than or equal to the upper boundary in the Range header.",
                ));
            }
            Some(upper) => Some(upper - offset + 1),
        };
        Ok(Some(Self { offset, limit }))
    }

    /// Intersects two ranges, taking the stricter bounds of both.
    pub fn intersect(self, other: Self) -> Self {
        let offset = self.offset.max(other.offset);
        let limit = match (self.limit, other.limit) {
            (None, None) => None,
            (Some(a), None) => Some(a.saturating_sub(offset.saturating_sub(self.offset))),
            (None, Some(b)) => Some(b.saturating_sub(offset.saturating_sub(other.offset))),
            (Some(a), Some(b)) => {
                let end_a = self.offset.saturating_add(a);
                let end_b = other.offset.saturating_add(b);
                let end = end_a.min(end_b);
                Some(end.saturating_sub(offset))
            }
        };
        Self { offset, limit }
    }

    /// `Content-Range` value, e.g. `0-9/100`, `*/0` or `0-24/*`.
    pub fn to_content_range(&self, total: Option<u64>, returned: usize) -> String {
        let total = match total {
            Some(total) => total.to_string(),
            None => "*".to_string(),
        };
        if returned == 0 {
            return format!("*/{total}");
        }
        let first = self.offset;
        let last = self.offset.saturating_add(returned as u64 - 1);
        format!("{first}-{last}/{total}")
    }

    /// Pagination links data (`total == 0` means an empty result set).
    pub fn is_empty(&self) -> bool {
        self.limit == Some(0)
    }

    /// Status of a read, mirroring `rangeStatusHeader` in PostgREST: the total
    /// is only known when the request asked for a count, so without it the
    /// status is always 200.
    pub fn status(&self, total: Option<u64>, returned: usize) -> StatusCode {
        let Some(total) = total else {
            return StatusCode::OK;
        };
        if self.offset > total {
            StatusCode::RANGE_NOT_SATISFIABLE
        } else if (returned as u64) < total {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        }
    }
}

fn parse_u64(field: &str, raw: &str) -> Result<u64, ApiError> {
    let trimmed = raw.trim();
    match trimmed.parse::<i64>() {
        Ok(value) if value < 0 => Err(ApiError::invalid_range(
            "Limit should be greater than or equal to zero.",
        )),
        Ok(value) => Ok(value as u64),
        Err(_) => Err(ApiError::invalid_range(format!(
            "{field} must be a non-negative integer, got '{raw}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_limit_and_offset() {
        let range = RangeQuery::from_params(Some("10"), Some("20"))
            .unwrap()
            .unwrap();
        assert_eq!(range.offset, 20);
        assert_eq!(range.limit, Some(10));
    }

    #[test]
    fn absent_params_mean_no_range() {
        assert!(RangeQuery::from_params(None, None).unwrap().is_none());
    }

    #[test]
    fn negative_limit_is_rejected() {
        let err = RangeQuery::from_params(Some("-1"), None).unwrap_err();
        assert_eq!(err.code, "PGRST103");
        assert_eq!(err.status, axum::http::StatusCode::RANGE_NOT_SATISFIABLE);
    }

    #[test]
    fn parses_range_headers() {
        assert_eq!(
            RangeQuery::from_header("0-9").unwrap().unwrap(),
            RangeQuery {
                offset: 0,
                limit: Some(10)
            }
        );
        assert_eq!(
            RangeQuery::from_header("items=20-").unwrap().unwrap(),
            RangeQuery {
                offset: 20,
                limit: None
            }
        );
    }

    #[test]
    fn rejects_inverted_range() {
        assert_eq!(
            RangeQuery::from_header("30-10").unwrap_err().code,
            "PGRST103"
        );
    }

    #[test]
    fn formats_content_range() {
        let range = RangeQuery {
            offset: 0,
            limit: Some(10),
        };
        assert_eq!(range.to_content_range(Some(100), 10), "0-9/100");
        assert_eq!(range.to_content_range(Some(0), 0), "*/0");
        assert_eq!(range.to_content_range(None, 3), "0-2/*");
    }

    #[test]
    fn reports_partial_content_and_unsatisfiable_ranges() {
        let second_page = RangeQuery {
            offset: 10,
            limit: Some(10),
        };
        // A full page out of a bigger table is a partial response.
        assert_eq!(
            second_page.status(Some(100), 10),
            StatusCode::PARTIAL_CONTENT
        );
        // A page smaller than the table total is a partial response, even when
        // it is the last page.
        assert_eq!(
            second_page.status(Some(20), 10),
            StatusCode::PARTIAL_CONTENT
        );
        assert_eq!(second_page.status(Some(10), 10), StatusCode::OK);
        // Without a count the total is unknown.
        assert_eq!(second_page.status(None, 10), StatusCode::OK);
        // An offset past the end is unsatisfiable, an offset at the end is not.
        assert_eq!(
            RangeQuery {
                offset: 11,
                limit: Some(10)
            }
            .status(Some(10), 0),
            StatusCode::RANGE_NOT_SATISFIABLE
        );
        assert_eq!(
            RangeQuery {
                offset: 10,
                limit: Some(10)
            }
            .status(Some(10), 0),
            StatusCode::PARTIAL_CONTENT
        );
    }

    #[test]
    fn intersects_ranges() {
        let params = RangeQuery {
            offset: 5,
            limit: Some(10),
        };
        let header = RangeQuery {
            offset: 0,
            limit: Some(8),
        };
        let merged = params.intersect(header);
        assert_eq!(merged.offset, 5);
        assert_eq!(merged.limit, Some(3));
    }
}
