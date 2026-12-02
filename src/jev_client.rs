use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};

use crate::jev_questions::{JevRequest, JevResponse};

static OP_CACHE: OnceLock<tokio::sync::Mutex<Option<(String, String)>>> = OnceLock::new();

/// Thin HTTP client for the TypeSafe System One endpoint. Every call is one fan-out request.
#[derive(Clone)]
pub struct JevClient {
    http: reqwest::Client,
    endpoint: String,
}

#[derive(Debug, Clone)]
pub struct JevResult {
    pub response: JevResponse,
    pub latency_ms: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JevFailure {
    MissingApiKey,
    Http(u16),
    RateLimited(Duration),
    Transport(String),
}

impl std::fmt::Display for JevFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JevFailure::MissingApiKey => {
                write!(f, "Add a TypeSafe key in Settings. Local search is available.")
            }
            JevFailure::RateLimited(_) => {
                write!(
                    f,
                    "Online ranking is busy. Using local search until the cooldown ends."
                )
            }
            JevFailure::Http(code) => {
                write!(f, "Ranking service returned HTTP {code}. Using local search.")
            }
            JevFailure::Transport(detail) => {
                if detail.contains("1Password") {
                    write!(f, "{detail} Using local search.")
                } else {
                    write!(f, "Online ranking is unavailable. Using local search.")
                }
            }
        }
    }
}

impl std::error::Error for JevFailure {}

impl JevClient {
    pub const ENDPOINT: &'static str = "https://api.typesafe.ai/v1/systemone";
    pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);

    pub fn new() -> Self {
        Self::with_endpoint(Self::ENDPOINT.to_string())
    }

    pub fn with_endpoint(endpoint: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Self::REQUEST_TIMEOUT)
            .connect_timeout(Self::REQUEST_TIMEOUT)
            .pool_max_idle_per_host(8)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { http, endpoint }
    }

    /// `TYPESAFE_API_KEY` from the environment first, then the saved settings key.
    pub fn resolve_api_key(saved: &str) -> Option<String> {
        if let Ok(env_key) = std::env::var("TYPESAFE_API_KEY") {
            let trimmed = env_key.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let trimmed = saved.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
        None
    }

    pub fn env_api_key_present() -> bool {
        std::env::var("TYPESAFE_API_KEY")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    }

    pub fn is_op_reference(value: &str) -> bool {
        value.trim().starts_with("op://")
    }

    /// Resolves a 1Password `op://...` secret reference via `op read` and caches it in memory
    /// (never written to disk). Concurrent requests coalesce on the same async mutex so `op read`
    /// only runs once. Plain API keys are returned as-is.
    pub async fn resolve_secret_reference(raw: &str) -> Result<String, JevFailure> {
        let trimmed = raw.trim();
        if !Self::is_op_reference(trimmed) {
            return Ok(trimmed.to_string());
        }
        let cache = OP_CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
        let mut guard = cache.lock().await;
        if let Some((ref cached_ref, ref secret)) = *guard {
            if cached_ref == trimmed && !secret.is_empty() {
                return Ok(secret.clone());
            }
        }
        let reference = trimmed.to_string();
        let output = tokio::time::timeout(
            Duration::from_secs(8),
            tokio::process::Command::new("op")
                .args(["read", "--no-newline", &reference])
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| JevFailure::Transport("1Password `op read` timed out.".to_string()))?
        .map_err(|e| JevFailure::Transport(format!("Could not run 1Password CLI (`op`): {e}")))?;

        if !output.status.success() {
            return Err(JevFailure::Transport(
                "Could not read 1Password secret reference.".to_string(),
            ));
        }
        let secret = String::from_utf8(output.stdout)
            .map_err(|_| JevFailure::Transport("Invalid UTF-8 from 1Password CLI.".to_string()))?
            .trim()
            .to_string();
        if secret.is_empty() {
            return Err(JevFailure::MissingApiKey);
        }
        *guard = Some((reference, secret.clone()));
        Ok(secret)
    }

    pub async fn ask(&self, request: &JevRequest, api_key: Option<&str>) -> Result<JevResult, JevFailure> {
        let raw_key = api_key
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or(JevFailure::MissingApiKey)?;
        let key = Self::resolve_secret_reference(raw_key).await?;
        let started = Instant::now();
        let response = self
            .http
            .post(&self.endpoint)
            .header("Authorization", format!("Bearer {key}"))
            .header("Content-Type", "application/json")
            .json(request)
            .send()
            .await
            .map_err(|e| JevFailure::Transport(e.to_string()))?;

        let status = response.status().as_u16();
        let retry_header = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);

        if status != 200 {
            if status == 429 || status == 529 {
                let delay = Self::retry_delay(retry_header.as_deref(), Utc::now());
                return Err(JevFailure::RateLimited(delay));
            }
            return Err(JevFailure::Http(status));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|e| JevFailure::Transport(e.to_string()))?;
        let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        let decoded: JevResponse = serde_json::from_slice(&bytes)
            .map_err(|e| JevFailure::Transport(format!("Invalid response JSON: {e}")))?;
        Ok(JevResult {
            response: decoded,
            latency_ms,
        })
    }

    pub fn retry_delay(value: Option<&str>, now: DateTime<Utc>) -> Duration {
        let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
            return Duration::from_secs(15);
        };
        if let Ok(seconds) = value.parse::<f64>() {
            if seconds.is_finite() {
                return Duration::from_secs_f64(seconds.clamp(1.0, 3600.0));
            }
        }
        if let Ok(parsed) = httpdate::parse_http_date(value) {
            let target = DateTime::<Utc>::from(parsed);
            let delay = (target - now).num_milliseconds() as f64 / 1000.0;
            if delay.is_finite() {
                return Duration::from_secs_f64(delay.clamp(1.0, 3600.0));
            }
        }
        // Fallback: try SystemTime if chrono conversion fails
        let _ = SystemTime::now();
        Duration::from_secs(15)
    }
}

impl Default for JevClient {
    fn default() -> Self {
        Self::new()
    }
}
