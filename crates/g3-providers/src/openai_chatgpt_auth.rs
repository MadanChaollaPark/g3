use anyhow::{Context, Result};
use axum::{extract::Query, response::Html, routing::get, Router};
use base64::Engine;
use chrono::{DateTime, Utc};
use rand::RngCore;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Digest;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{oneshot, Mutex as TokioMutex};

pub const CHATGPT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

const DEFAULT_ISSUER: &str = "https://auth.openai.com";
const DEFAULT_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const DEFAULT_REDIRECT_PORT: u16 = 1455;
const DEFAULT_ORIGINATOR: &str = "codex_cli_rs";
const TOKEN_REFRESH_INTERVAL_DAYS: i64 = 8;
const TOKEN_EXPIRY_BUFFER_SECONDS: i64 = 60;
const DEVICE_AUTH_TIMEOUT_SECONDS: u64 = 15 * 60;
const OPENAI_CHATGPT_SCOPES: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";

#[derive(Debug, Clone)]
pub struct OpenAIChatGptAuth {
    client: Client,
    issuer: String,
    client_id: String,
    redirect_port: u16,
    use_device_code: bool,
    cache: ChatGptTokenCache,
}

#[derive(Debug, Clone)]
pub struct ChatGptAccessToken {
    pub access_token: String,
    pub account_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpenAIChatGptAuthOptions {
    pub issuer: Option<String>,
    pub client_id: Option<String>,
    pub redirect_port: Option<u16>,
    pub use_device_code: bool,
}

impl OpenAIChatGptAuth {
    pub fn new(options: OpenAIChatGptAuthOptions) -> Result<Self> {
        let issuer = options
            .issuer
            .unwrap_or_else(|| DEFAULT_ISSUER.to_string())
            .trim_end_matches('/')
            .to_string();
        let client_id = options
            .client_id
            .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string());
        let redirect_port = options.redirect_port.unwrap_or(DEFAULT_REDIRECT_PORT);
        let cache = ChatGptTokenCache::new(&issuer, &client_id);

        Ok(Self {
            client: Client::new(),
            issuer,
            client_id,
            redirect_port,
            use_device_code: options.use_device_code,
            cache,
        })
    }

    pub fn is_device_code(&self) -> bool {
        self.use_device_code
    }

    pub async fn access_token(&self) -> Result<ChatGptAccessToken> {
        if let Some(token) = self.cache.load_token()? {
            if !token.needs_refresh() {
                return Ok(token.into_access_token());
            }

            match self.refresh_token(&token).await {
                Ok(refreshed) => {
                    self.cache.save_token(&refreshed)?;
                    return Ok(refreshed.into_access_token());
                }
                Err(err) => {
                    tracing::warn!("Failed to refresh OpenAI ChatGPT token: {}", err);
                }
            }
        }

        let token = if self.use_device_code {
            self.login_with_device_code().await?
        } else {
            self.login_with_browser().await?
        };
        self.cache.save_token(&token)?;
        Ok(token.into_access_token())
    }

    pub async fn force_refresh(&self) -> Result<ChatGptAccessToken> {
        if let Some(token) = self.cache.load_token()? {
            if let Ok(refreshed) = self.refresh_token(&token).await {
                self.cache.save_token(&refreshed)?;
                return Ok(refreshed.into_access_token());
            }
        }

        let token = if self.use_device_code {
            self.login_with_device_code().await?
        } else {
            self.login_with_browser().await?
        };
        self.cache.save_token(&token)?;
        Ok(token.into_access_token())
    }

    async fn refresh_token(&self, old_token: &ChatGptTokenData) -> Result<ChatGptTokenData> {
        let request_body = json!({
            "client_id": self.client_id,
            "grant_type": "refresh_token",
            "refresh_token": old_token.refresh_token,
        });

        let response = self
            .client
            .post(format!("{}/oauth/token", self.issuer))
            .header("Content-Type", "application/json")
            .json(&request_body)
            .send()
            .await
            .context("failed to refresh OpenAI ChatGPT token")?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("token refresh failed with status {}: {}", status, body);
        }

        let refreshed: TokenRefreshResponse = response
            .json()
            .await
            .context("failed to decode OpenAI ChatGPT refresh response")?;

        let id_token = refreshed
            .id_token
            .unwrap_or_else(|| old_token.id_token.clone());
        let access_token = refreshed
            .access_token
            .unwrap_or_else(|| old_token.access_token.clone());
        let refresh_token = refreshed
            .refresh_token
            .unwrap_or_else(|| old_token.refresh_token.clone());

        Ok(ChatGptTokenData::new(id_token, access_token, refresh_token))
    }

    async fn login_with_browser(&self) -> Result<ChatGptTokenData> {
        let pkce = PkceCodes::generate();
        let state = generate_state();
        let (code_tx, code_rx) = oneshot::channel();
        let code_tx = Arc::new(TokioMutex::new(Some(code_tx)));
        let expected_state = state.clone();

        let app = Router::new().route(
            "/auth/callback",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let code_tx = Arc::clone(&code_tx);
                let expected_state = expected_state.clone();
                async move {
                    let code = params.get("code").cloned();
                    let received_state = params.get("state").cloned();
                    if let (Some(code), Some(received_state)) = (code, received_state) {
                        if received_state == expected_state {
                            if let Some(sender) = code_tx.lock().await.take() {
                                let _ = sender.send(code);
                            }
                            return Html(
                                "<h2>G3 Authentication Success</h2><p>You can close this window and return to your terminal.</p>",
                            );
                        }
                        return Html("<h2>Error</h2><p>State mismatch.</p>");
                    }
                    Html("<h2>Error</h2><p>Authentication failed.</p>")
                }
            }),
        );

        let listener = bind_login_listener(self.redirect_port).await?;
        let actual_port = listener.local_addr()?.port();
        let redirect_uri = format!("http://localhost:{actual_port}/auth/callback");
        let auth_url =
            build_authorize_url(&self.issuer, &self.client_id, &redirect_uri, &pkce, &state)?;

        let server_handle = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                tracing::warn!("OpenAI ChatGPT OAuth callback server failed: {}", err);
            }
        });

        println!(
            "Starting OpenAI ChatGPT login on http://localhost:{actual_port}. If your browser does not open, visit:\n\n{auth_url}\n"
        );
        if webbrowser::open(&auth_url).is_err() {
            println!("Open this URL in your browser to sign in:\n\n{auth_url}\n");
        }

        let code = tokio::time::timeout(Duration::from_secs(DEVICE_AUTH_TIMEOUT_SECONDS), code_rx)
            .await
            .map_err(|_| anyhow::anyhow!("OpenAI ChatGPT authentication timed out"))??;
        server_handle.abort();

        self.exchange_code_for_token(&code, &redirect_uri, &pkce)
            .await
    }

    async fn login_with_device_code(&self) -> Result<ChatGptTokenData> {
        let api_base_url = format!("{}/api/accounts", self.issuer);
        let user_code = self.request_device_user_code(&api_base_url).await?;
        println!(
            "\nSign in with ChatGPT using device code authorization:\n\n1. Open this link:\n   {}/codex/device\n\n2. Enter this one-time code:\n   {}\n\nDevice codes are sensitive. Do not share this code.\n",
            self.issuer, user_code.user_code
        );

        let code = self
            .poll_device_token(
                &api_base_url,
                &user_code.device_auth_id,
                &user_code.user_code,
                user_code.interval,
            )
            .await?;
        let pkce = PkceCodes {
            code_verifier: code.code_verifier,
            code_challenge: code.code_challenge,
        };
        let redirect_uri = format!("{}/deviceauth/callback", self.issuer);

        self.exchange_code_for_token(&code.authorization_code, &redirect_uri, &pkce)
            .await
    }

    async fn request_device_user_code(&self, api_base_url: &str) -> Result<DeviceUserCodeResponse> {
        let response = self
            .client
            .post(format!("{api_base_url}/deviceauth/usercode"))
            .header("Content-Type", "application/json")
            .json(&json!({ "client_id": self.client_id }))
            .send()
            .await
            .context("failed to request OpenAI ChatGPT device code")?;

        if response.status() == StatusCode::NOT_FOUND {
            anyhow::bail!("OpenAI ChatGPT device-code login is not enabled for this auth server");
        }
        if !response.status().is_success() {
            anyhow::bail!(
                "OpenAI ChatGPT device-code request failed with status {}",
                response.status()
            );
        }

        response
            .json()
            .await
            .context("failed to decode OpenAI ChatGPT device-code response")
    }

    async fn poll_device_token(
        &self,
        api_base_url: &str,
        device_auth_id: &str,
        user_code: &str,
        interval: u64,
    ) -> Result<DeviceCodeSuccessResponse> {
        let start = std::time::Instant::now();
        let interval = Duration::from_secs(interval.max(1));
        loop {
            let response = self
                .client
                .post(format!("{api_base_url}/deviceauth/token"))
                .header("Content-Type", "application/json")
                .json(&json!({
                    "device_auth_id": device_auth_id,
                    "user_code": user_code,
                }))
                .send()
                .await
                .context("failed to poll OpenAI ChatGPT device token")?;

            if response.status().is_success() {
                return response
                    .json()
                    .await
                    .context("failed to decode OpenAI ChatGPT device token response");
            }

            if response.status() == StatusCode::FORBIDDEN
                || response.status() == StatusCode::NOT_FOUND
            {
                if start.elapsed() >= Duration::from_secs(DEVICE_AUTH_TIMEOUT_SECONDS) {
                    anyhow::bail!("OpenAI ChatGPT device authentication timed out");
                }
                tokio::time::sleep(interval).await;
                continue;
            }

            anyhow::bail!(
                "OpenAI ChatGPT device authentication failed with status {}",
                response.status()
            );
        }
    }

    async fn exchange_code_for_token(
        &self,
        code: &str,
        redirect_uri: &str,
        pkce: &PkceCodes,
    ) -> Result<ChatGptTokenData> {
        let params = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", &self.client_id),
            ("code_verifier", &pkce.code_verifier),
        ];

        let response = self
            .client
            .post(format!("{}/oauth/token", self.issuer))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&params)
            .send()
            .await
            .context("failed to exchange OpenAI ChatGPT authorization code")?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("token exchange failed with status {}: {}", status, body);
        }

        let tokens: TokenExchangeResponse = response
            .json()
            .await
            .context("failed to decode OpenAI ChatGPT token exchange response")?;

        Ok(ChatGptTokenData::new(
            tokens.id_token,
            tokens.access_token,
            tokens.refresh_token,
        ))
    }
}

async fn bind_login_listener(preferred_port: u16) -> Result<tokio::net::TcpListener> {
    let preferred_addr = SocketAddr::from(([127, 0, 0, 1], preferred_port));
    match tokio::net::TcpListener::bind(preferred_addr).await {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            let fallback_addr = SocketAddr::from(([127, 0, 0, 1], 0));
            tokio::net::TcpListener::bind(fallback_addr)
                .await
                .context("failed to bind OpenAI ChatGPT OAuth callback listener")
        }
        Err(err) => Err(err).context("failed to bind OpenAI ChatGPT OAuth callback listener"),
    }
}

fn build_authorize_url(
    issuer: &str,
    client_id: &str,
    redirect_uri: &str,
    pkce: &PkceCodes,
    state: &str,
) -> Result<String> {
    let params = [
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("scope", OPENAI_CHATGPT_SCOPES),
        ("code_challenge", &pkce.code_challenge),
        ("code_challenge_method", "S256"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("state", state),
        ("originator", DEFAULT_ORIGINATOR),
    ];
    Ok(format!(
        "{}/oauth/authorize?{}",
        issuer.trim_end_matches('/'),
        serde_urlencoded::to_string(params)?
    ))
}

fn generate_state() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[derive(Debug, Clone)]
struct PkceCodes {
    code_verifier: String,
    code_challenge: String,
}

impl PkceCodes {
    fn generate() -> Self {
        let mut bytes = [0u8; 64];
        rand::thread_rng().fill_bytes(&mut bytes);
        let code_verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let digest = sha2::Sha256::digest(code_verifier.as_bytes());
        let code_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        Self {
            code_verifier,
            code_challenge,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatGptTokenData {
    id_token: String,
    access_token: String,
    refresh_token: String,
    account_id: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    last_refresh: DateTime<Utc>,
}

impl ChatGptTokenData {
    fn new(id_token: String, access_token: String, refresh_token: String) -> Self {
        let account_id = extract_chatgpt_account_id(&id_token)
            .or_else(|| extract_chatgpt_account_id(&access_token));
        let expires_at = extract_jwt_expiry(&access_token);

        Self {
            id_token,
            access_token,
            refresh_token,
            account_id,
            expires_at,
            last_refresh: Utc::now(),
        }
    }

    fn needs_refresh(&self) -> bool {
        if let Some(expires_at) = self.expires_at {
            return expires_at
                <= Utc::now() + chrono::Duration::seconds(TOKEN_EXPIRY_BUFFER_SECONDS);
        }
        self.last_refresh <= Utc::now() - chrono::Duration::days(TOKEN_REFRESH_INTERVAL_DAYS)
    }

    fn into_access_token(self) -> ChatGptAccessToken {
        ChatGptAccessToken {
            access_token: self.access_token,
            account_id: self.account_id,
        }
    }
}

#[derive(Debug, Clone)]
struct ChatGptTokenCache {
    cache_path: PathBuf,
}

impl ChatGptTokenCache {
    fn new(issuer: &str, client_id: &str) -> Self {
        let mut hasher = sha2::Sha256::new();
        hasher.update(issuer.as_bytes());
        hasher.update(client_id.as_bytes());
        hasher.update(OPENAI_CHATGPT_SCOPES.as_bytes());
        let hash = format!("{:x}", hasher.finalize());

        let mut cache_path = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        cache_path.push("g3");
        cache_path.push("openai");
        cache_path.push("oauth");
        cache_path.push(format!("{hash}.json"));

        Self { cache_path }
    }

    fn load_token(&self) -> Result<Option<ChatGptTokenData>> {
        if !self.cache_path.exists() {
            return Ok(None);
        }
        let contents = fs::read_to_string(&self.cache_path)?;
        let token = serde_json::from_str::<ChatGptTokenData>(&contents)?;
        Ok(Some(token))
    }

    fn save_token(&self, token: &ChatGptTokenData) -> Result<()> {
        if let Some(parent) = self.cache_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let serialized = serde_json::to_string_pretty(token)?;
        let mut options = OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            options.mode(0o600);
        }
        let mut file = options.open(&self.cache_path)?;
        file.write_all(serialized.as_bytes())?;
        file.flush()?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct TokenExchangeResponse {
    id_token: String,
    access_token: String,
    refresh_token: String,
}

#[derive(Debug, Deserialize)]
struct TokenRefreshResponse {
    id_token: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeviceUserCodeResponse {
    device_auth_id: String,
    #[serde(alias = "user_code", alias = "usercode")]
    user_code: String,
    #[serde(default, deserialize_with = "deserialize_interval")]
    interval: u64,
}

#[derive(Debug, Deserialize)]
struct DeviceCodeSuccessResponse {
    authorization_code: String,
    code_challenge: String,
    code_verifier: String,
}

fn deserialize_interval<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Number(number) => number
            .as_u64()
            .ok_or_else(|| serde::de::Error::custom("invalid interval")),
        Value::String(text) => text.trim().parse::<u64>().map_err(serde::de::Error::custom),
        _ => Err(serde::de::Error::custom("invalid interval")),
    }
}

fn extract_jwt_expiry(jwt: &str) -> Option<DateTime<Utc>> {
    let claims = decode_jwt_claims(jwt)?;
    let exp = claims.get("exp")?.as_i64()?;
    DateTime::<Utc>::from_timestamp(exp, 0)
}

fn extract_chatgpt_account_id(jwt: &str) -> Option<String> {
    let claims = decode_jwt_claims(jwt)?;
    claims
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .or_else(|| claims.get("chatgpt_account_id").and_then(Value::as_str))
        .map(str::to_string)
}

fn decode_jwt_claims(jwt: &str) -> Option<Value> {
    let mut parts = jwt.split('.');
    let (_header, payload, _signature) = (parts.next()?, parts.next()?, parts.next()?);
    if payload.is_empty() {
        return None;
    }

    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unsigned_jwt(payload: Value) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_string(&payload).unwrap());
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn parses_chatgpt_account_id_from_namespaced_claim() {
        let token = unsigned_jwt(json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acc_123"
            }
        }));

        assert_eq!(
            extract_chatgpt_account_id(&token),
            Some("acc_123".to_string())
        );
    }

    #[test]
    fn token_refreshes_when_access_token_is_expiring() {
        let token = ChatGptTokenData::new(
            unsigned_jwt(json!({})),
            unsigned_jwt(json!({ "exp": Utc::now().timestamp() + 10 })),
            "refresh".to_string(),
        );

        assert!(token.needs_refresh());
    }
}
