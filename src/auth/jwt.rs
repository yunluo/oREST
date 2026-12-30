//! JWT authentication, mirroring `PostgREST/Auth/Jwt.hs`.
//!
//! Codes, messages and the `WWW-Authenticate` header follow the reference
//! implementation exactly (`Error.hs`):
//!
//! * PGRST300 - the server has no JWT secret but a token was sent
//! * PGRST301 - the token could not be decoded
//! * PGRST302 - anonymous access is disabled and no token was sent
//! * PGRST303 - the claims are invalid (expired, wrong audience, ...)
//! * PGRST304 - `?access_token=` was sent while `allow-query-token` is off

use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde_json::{Map, Value, json};

use crate::config::AuthConfig;
use crate::error::ApiError;

#[derive(Debug, Clone, Default)]
pub struct AuthContext {
    /// Role taken from the JWT claim, or the anonymous role.
    pub role: Option<String>,
    /// Claims published to the database through `SYS_CONTEXT`.
    pub claims: Value,
}

pub struct JwtAuthenticator {
    secret: Option<String>,
    audience: Option<String>,
    role_claim_key: String,
    /// Whether `?access_token=` may authenticate; off by default because a
    /// token embedded in the URL leaks through browser history, proxy logs
    /// and the `Referer` header.
    allow_query_token: bool,
}

impl JwtAuthenticator {
    pub fn new(
        secret: Option<String>,
        audience: Option<String>,
        role_claim_key: String,
        allow_query_token: bool,
    ) -> Self {
        Self {
            secret,
            audience,
            role_claim_key,
            allow_query_token,
        }
    }

    pub fn from_config(config: &AuthConfig) -> Self {
        Self::new(
            config.jwt_secret.clone(),
            config.jwt_aud.clone(),
            config.role_claim_key.clone(),
            config.allow_query_token,
        )
    }

    /// Whether `?access_token=` may authenticate (`allow-query-token`).
    pub fn allows_query_token(&self) -> bool {
        self.allow_query_token
    }

    /// Validates a token taken from `?access_token=` against the
    /// `allow-query-token` switch. The switch is off by default; while off,
    /// sending one is a hard 401 rather than a silent ignore, so a client
    /// never wonders why its token does not work.
    pub fn query_access_token<'a>(
        &self,
        value: Option<&'a str>,
    ) -> Result<Option<&'a str>, ApiError> {
        let Some(value) = value else {
            return Ok(None);
        };
        if !self.allow_query_token {
            return Err(ApiError::jwt(
                "PGRST304",
                "`?access_token=` is disabled; send the token in the Authorization: Bearer header",
                StatusCode::UNAUTHORIZED,
            ));
        }
        Ok(Some(value))
    }

    /// Token from `Authorization: Bearer <token>` or from `?access_token=`.
    pub fn token_from(headers: &HeaderMap, access_token: Option<&str>) -> Option<String> {
        if let Some(value) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
            if let Some(token) = value.strip_prefix("Bearer ") {
                let token = token.trim();
                if !token.is_empty() {
                    return Some(token.to_string());
                }
            }
        }
        access_token
            .filter(|token| !token.is_empty())
            .map(|token| token.to_string())
    }

    pub fn authenticate(
        &self,
        token: Option<&str>,
        anon_role: Option<&str>,
    ) -> Result<AuthContext, ApiError> {
        let Some(token) = token else {
            return match anon_role {
                Some(role) => Ok(AuthContext {
                    role: Some(role.to_string()),
                    claims: json!({}),
                }),
                None => Err(ApiError::jwt(
                    "PGRST302",
                    "Anonymous access is disabled",
                    StatusCode::UNAUTHORIZED,
                )
                .with_www_authenticate("Bearer")),
            };
        };

        let Some(secret) = &self.secret else {
            return Err(ApiError::jwt(
                "PGRST300",
                "Server lacks JWT secret",
                StatusCode::INTERNAL_SERVER_ERROR,
            ));
        };

        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = true;
        validation.validate_nbf = true;
        // Like PostgREST, tokens without `exp`/`nbf` are accepted; the claims
        // are only validated when present.
        validation.required_spec_claims.clear();
        if let Some(audience) = &self.audience {
            validation.set_audience(&[audience]);
        } else {
            validation.validate_aud = false;
        }

        let decoding_key = DecodingKey::from_secret(secret.as_bytes()).map_err(|_| {
            ApiError::jwt(
                "PGRST301",
                "JWT couldn't be decoded",
                StatusCode::UNAUTHORIZED,
            )
        })?;
        let decoded = decode::<Value>(token, &decoding_key, &validation)
            .map_err(|error| decode_error(error.kind()))?;

        let claims = decoded.claims;
        // jsonwebtoken does not validate `iat`; PostgREST rejects a token
        // issued in the future with a 30 second clock skew allowance.
        if let Some(issued_at) = claims.get("iat").and_then(Value::as_i64) {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0);
            if issued_at > now + 30 {
                return Err(ApiError::jwt(
                    "PGRST303",
                    "JWT not yet valid",
                    StatusCode::UNAUTHORIZED,
                )
                .with_www_authenticate(invalid_token_header("JWT not yet valid")));
            }
        }

        let role = self
            .role_claim(&claims)
            .or_else(|| anon_role.map(str::to_string))
            .ok_or_else(|| {
                // PostgREST returns PGRST302 when neither the role claim nor
                // `db-anon-role` yields a role: the token is valid, but no
                // database role can be assumed.
                ApiError::jwt(
                    "PGRST302",
                    "Anonymous access is disabled",
                    StatusCode::UNAUTHORIZED,
                )
                .with_www_authenticate("Bearer")
            })?;

        Ok(AuthContext {
            role: Some(role),
            claims,
        })
    }

    /// Reads the configured role claim. PostgREST's `jwt-role-claim-key` is a
    /// JSPath expression (`.role`, `.app_metadata.role`); a plain claim name
    /// works as well. Non-string values are rendered as JSON text, matching
    /// PostgREST's `unquoted` helper.
    fn role_claim(&self, claims: &Value) -> Option<String> {
        let segments: Vec<&str> = self
            .role_claim_key
            .split('.')
            .map(str::trim)
            .filter(|segment| !segment.is_empty())
            .collect();
        if segments.is_empty() {
            return None;
        }
        let mut current = claims;
        for segment in segments {
            current = current.get(segment)?;
        }
        match current {
            Value::String(text) => Some(text.clone()),
            Value::Null => None,
            other => Some(other.to_string()),
        }
    }

    /// Claims rendered as a JSON object for `request.jwt.claims`.
    pub fn claims_json(context: &AuthContext) -> String {
        let mut map = match context.claims.clone() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        if let Some(role) = &context.role {
            map.insert("role".to_string(), Value::String(role.clone()));
        }
        Value::Object(map).to_string()
    }
}

fn decode_error(kind: &jsonwebtoken::errors::ErrorKind) -> ApiError {
    use jsonwebtoken::errors::ErrorKind as Kind;

    let message = match kind {
        Kind::ExpiredSignature => {
            return ApiError::jwt("PGRST303", "JWT expired", StatusCode::UNAUTHORIZED)
                .with_www_authenticate(invalid_token_header("JWT expired"));
        }
        Kind::ImmatureSignature => {
            return ApiError::jwt("PGRST303", "JWT not yet valid", StatusCode::UNAUTHORIZED)
                .with_www_authenticate(invalid_token_header("JWT not yet valid"));
        }
        Kind::InvalidAudience => {
            return ApiError::jwt("PGRST303", "JWT not in audience", StatusCode::UNAUTHORIZED)
                .with_www_authenticate(invalid_token_header("JWT not in audience"));
        }
        Kind::InvalidAlgorithm | Kind::InvalidAlgorithmName => {
            "Wrong or unsupported encoding algorithm"
        }
        Kind::InvalidSignature => "JWT cryptographic operation failed",
        Kind::Base64(_) | Kind::Json(_) | Kind::Utf8(_) => "JWT couldn't be decoded",
        _ => "JWT couldn't be decoded",
    };
    ApiError::jwt("PGRST301", message, StatusCode::UNAUTHORIZED)
        .with_www_authenticate(invalid_token_header(message))
}

fn invalid_token_header(message: &str) -> String {
    format!(
        "Bearer error=\"invalid_token\", error_description=\"{}\"",
        message.replace('"', "'")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode};

    fn token(secret: &str, claims: Value) -> String {
        let key = EncodingKey::from_secret(secret.as_bytes()).unwrap();
        encode(&Header::new(Algorithm::HS256), &claims, &key).unwrap()
    }

    #[test]
    fn anonymous_access_uses_the_anon_role() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), false);
        let context = auth.authenticate(None, Some("anon")).unwrap();
        assert_eq!(context.role.as_deref(), Some("anon"));
    }

    #[test]
    fn query_tokens_are_rejected_by_default() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), false);
        let error = auth.query_access_token(Some("tok")).unwrap_err();
        assert_eq!(error.code, "PGRST304");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
        // Absence stays fine: the switch only refuses the parameter itself.
        assert_eq!(auth.query_access_token(None).unwrap(), None);
    }

    #[test]
    fn query_tokens_pass_when_the_switch_is_on() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), true);
        assert_eq!(auth.query_access_token(Some("tok")).unwrap(), Some("tok"));
        assert_eq!(auth.query_access_token(None).unwrap(), None);
    }

    #[test]
    fn anonymous_access_can_be_disabled() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), false);
        let error = auth.authenticate(None, None).unwrap_err();
        assert_eq!(error.code, "PGRST302");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn reads_the_role_claim() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), false);
        let token = token("secret", json!({"role": "admin", "sub": "1"}));
        let context = auth.authenticate(Some(&token), Some("anon")).unwrap();
        assert_eq!(context.role.as_deref(), Some("admin"));
    }

    #[test]
    fn missing_role_claim_falls_back_to_anon() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), false);
        let token = token("secret", json!({"sub": "1"}));
        let context = auth.authenticate(Some(&token), Some("anon")).unwrap();
        assert_eq!(context.role.as_deref(), Some("anon"));
    }

    #[test]
    fn a_token_without_a_role_and_no_anon_role_is_rejected() {
        // A validly signed token that carries no role must not silently run as
        // the connecting user when anonymous access is disabled.
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), false);
        let token = token("secret", json!({"sub": "1"}));
        let error = auth.authenticate(Some(&token), None).unwrap_err();
        assert_eq!(error.code, "PGRST302");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn a_future_nbf_claim_is_rejected() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), false);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let token = token("secret", json!({"role": "admin", "nbf": now + 3600}));
        let error = auth.authenticate(Some(&token), Some("anon")).unwrap_err();
        assert_eq!(error.code, "PGRST303");
    }

    #[test]
    fn dotted_role_claim_paths_are_supported() {
        let auth = JwtAuthenticator::new(
            Some("secret".into()),
            None,
            ".app_metadata.role".into(),
            false,
        );
        let nested = self::token(
            "secret",
            json!({"app_metadata": {"role": "admin"}, "role": "anon"}),
        );
        let context = auth.authenticate(Some(&nested), Some("anon")).unwrap();
        assert_eq!(context.role.as_deref(), Some("admin"));

        let auth = JwtAuthenticator::new(Some("secret".into()), None, ".role".into(), false);
        let flat = self::token("secret", json!({"role": "admin"}));
        let context = auth.authenticate(Some(&flat), Some("anon")).unwrap();
        assert_eq!(context.role.as_deref(), Some("admin"));
    }

    #[test]
    fn rejects_tokens_signed_with_another_key() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), false);
        let token = token("other", json!({"role": "admin"}));
        let error = auth.authenticate(Some(&token), Some("anon")).unwrap_err();
        assert_eq!(error.code, "PGRST301");
    }

    #[test]
    fn rejects_expired_tokens() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into(), false);
        let token = token("secret", json!({"role": "admin", "exp": 1}));
        let error = auth.authenticate(Some(&token), Some("anon")).unwrap_err();
        assert_eq!(error.code, "PGRST303");
        assert!(error.www_authenticate.unwrap().contains("invalid_token"));
    }

    #[test]
    fn missing_secret_is_a_server_error() {
        let auth = JwtAuthenticator::new(None, None, "role".into(), false);
        let error = auth
            .authenticate(Some("whatever"), Some("anon"))
            .unwrap_err();
        assert_eq!(error.code, "PGRST300");
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
