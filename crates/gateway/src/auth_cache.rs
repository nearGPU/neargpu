use anyhow::Result;
use axum::http::HeaderMap;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct ValidatedCaller {
    pub key_id: String,
    pub allowed_models: Vec<String>,
    pub provider_id: Option<String>,
}

impl ValidatedCaller {
    pub fn can_access_target(&self, base_model_id: &str, target_provider: Option<&str>) -> bool {
        if self
            .allowed_models
            .iter()
            .any(|m| m == "*" || m == base_model_id)
        {
            return true;
        }
        if let Some(prov) = target_provider {
            let qualified = format!("{base_model_id}@{prov}");
            return self.allowed_models.iter().any(|m| m == &qualified);
        }
        false
    }
}

struct CachedEntry {
    caller: ValidatedCaller,
    expires_at: Instant,
}

#[derive(Serialize)]
struct VerifyKeyReq<'a> {
    token: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerifyKeyResp {
    valid: bool,
    key_id: Option<String>,
    allowed_models: Option<Vec<String>>,
    provider_id: Option<String>,
}

pub struct AuthVerifier {
    http: reqwest::Client,
    control_plane_url: String,
    internal_secret: String,
    cache: DashMap<String, CachedEntry>,
    ttl: Duration,
}

impl AuthVerifier {
    pub fn new(control_plane_url: String, internal_secret: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            control_plane_url: control_plane_url.trim_end_matches('/').to_string(),
            internal_secret,
            cache: DashMap::new(),
            ttl: Duration::from_secs(60),
        }
    }

    pub fn extract_token(headers: &HeaderMap) -> Option<String> {
        if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok())
            && let Some(tok) = auth
                .strip_prefix("Bearer ")
                .or_else(|| auth.strip_prefix("bearer "))
        {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(api_key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
            let trimmed = api_key.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        None
    }

    pub async fn verify_headers(&self, headers: &HeaderMap) -> Result<Option<ValidatedCaller>> {
        let Some(token) = Self::extract_token(headers) else {
            return Ok(None);
        };

        if let Some(entry) = self.cache.get(&token)
            && entry.expires_at > Instant::now()
        {
            return Ok(Some(entry.caller.clone()));
        }

        let resp: VerifyKeyResp = self
            .http
            .post(format!("{}/internal/verify-key", self.control_plane_url))
            .header("x-internal-secret", &self.internal_secret)
            .json(&VerifyKeyReq { token: &token })
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        if !resp.valid {
            return Ok(None);
        }

        let caller = ValidatedCaller {
            key_id: resp.key_id.unwrap_or_else(|| "unknown".to_string()),
            allowed_models: resp.allowed_models.unwrap_or_else(|| vec!["*".to_string()]),
            provider_id: resp
                .provider_id
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty()),
        };

        self.cache.insert(
            token,
            CachedEntry {
                caller: caller.clone(),
                expires_at: Instant::now() + self.ttl,
            },
        );
        Ok(Some(caller))
    }
}
