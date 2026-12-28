//! JWT authentication, mirroring `PostgREST/Auth/Jwt.hs`.
//!
//! Codes, messages and the `WWW-Authenticate` header follow the reference
//! implementation exactly (`Error.hs`):
//!
//! * PGRST300 - the server has no JWT secret but a token was sent
//! * PGRST301 - the token could not be decoded
//! * PGRST302 - anonymous access is disabled and no token was sent
//! * PGRST303 - the claims are invalid (expired, wrong audience, ...)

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
}

impl JwtAuthenticator {
    pub fn new(secret: Option<String>, audience: Option<String>, role_claim_key: String) -> Self {
        Self {
            secret,
            audience,
            role_claim_key,
        }
    }

    pub fn from_config(config: &AuthConfig) -> Self {
        Self::new(
            config.jwt_secret.clone(),
            config.jwt_aud.clone(),
            config.role_claim_key.clone(),
        )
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
        // Like PostgREST, tokens without `exp` are accepted; the claim is only
        // validated when it is present.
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
        let role = claims
            .get(&self.role_claim_key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| anon_role.map(str::to_string));

        Ok(AuthContext { role, claims })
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
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into());
        let context = auth.authenticate(None, Some("anon")).unwrap();
        assert_eq!(context.role.as_deref(), Some("anon"));
    }

    #[test]
    fn anonymous_access_can_be_disabled() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into());
        let error = auth.authenticate(None, None).unwrap_err();
        assert_eq!(error.code, "PGRST302");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn reads_the_role_claim() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into());
        let token = token("secret", json!({"role": "admin", "sub": "1"}));
        let context = auth.authenticate(Some(&token), Some("anon")).unwrap();
        assert_eq!(context.role.as_deref(), Some("admin"));
    }

    #[test]
    fn missing_role_claim_falls_back_to_anon() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into());
        let token = token("secret", json!({"sub": "1"}));
        let context = auth.authenticate(Some(&token), Some("anon")).unwrap();
        assert_eq!(context.role.as_deref(), Some("anon"));
    }

    #[test]
    fn rejects_tokens_signed_with_another_key() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into());
        let token = token("other", json!({"role": "admin"}));
        let error = auth.authenticate(Some(&token), Some("anon")).unwrap_err();
        assert_eq!(error.code, "PGRST301");
    }

    #[test]
    fn rejects_expired_tokens() {
        let auth = JwtAuthenticator::new(Some("secret".into()), None, "role".into());
        let token = token("secret", json!({"role": "admin", "exp": 1}));
        let error = auth.authenticate(Some(&token), Some("anon")).unwrap_err();
        assert_eq!(error.code, "PGRST303");
        assert!(error.www_authenticate.unwrap().contains("invalid_token"));
    }

    #[test]
    fn missing_secret_is_a_server_error() {
        let auth = JwtAuthenticator::new(None, None, "role".into());
        let error = auth
            .authenticate(Some("whatever"), Some("anon"))
            .unwrap_err();
        assert_eq!(error.code, "PGRST300");
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
