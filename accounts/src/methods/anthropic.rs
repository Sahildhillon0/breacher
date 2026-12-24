//! Sign in with Anthropic: OAuth PKCE, the flow OpenCode offers and omo uses.
//!
//! Two modes:
//!
//! * [`Mode::Subscription`] signs in to a Claude subscription (Pro, Max, Team) at
//!   `claude.com/cai/oauth/authorize`. What comes back is a Bearer access token with an expiry
//!   and a refresh token; [`AnthropicIssuer`] renews and revokes it.
//! * [`Mode::Console`] signs in to an Anthropic Console account at
//!   `platform.claude.com/oauth/authorize` and turns the short-lived OAuth token into a permanent
//!   API key (`api.anthropic.com/api/oauth/claude_cli/create_api_key`), as OpenCode's "Create an
//!   API Key" does.
//!
//! Both are the code-paste flow, not a loopback one: Anthropic redirects to
//! `platform.claude.com/oauth/code/callback`, a page that shows the code, and the user pastes it
//! back here (it looks like `code#state`). No listener is involved.
//!
//! These are Claude Code's own public OAuth client values; see DESIGN.md D-136 for why this
//! exists here at all.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use breacher_contracts::{Credential, ProviderId, Secret, Timestamp};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::issuer::{RATE_LIMIT_TRIES, RenewError, Renewed, TokenIssuer, TokenKind, rate_limit_wait};

use super::{SignInError, pkce};

/// Where the subscription sign-in is approved.
pub const SUBSCRIPTION_AUTH_URL: &str = "https://claude.com/cai/oauth/authorize";
/// Where the Console sign-in is approved.
pub const CONSOLE_AUTH_URL: &str = "https://platform.claude.com/oauth/authorize";
/// Where a code is exchanged for tokens (and a refresh token for a new access token).
pub const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
/// Where the Console sign-in turns its OAuth token into an API key.
pub const API_KEY_URL: &str = "https://api.anthropic.com/api/oauth/claude_cli/create_api_key";
/// Where tokens are revoked.
pub const REVOKE_URL: &str = "https://auth.claude.com/v1/oauth/revoke";
/// The page Anthropic sends the browser back to; it shows the code to paste.
pub const REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
/// Claude Code's public OAuth client id.
pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// The scopes Claude Code asks for: the Console's API key creation, the profile, inference, and
/// the rest of Claude Code's own.
pub const SCOPES: &str =
    "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
/// The provider id Anthropic accounts are stored under.
pub const PROVIDER: &str = "anthropic";
/// How long one HTTP request may take.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// The User-Agent sent to the token endpoint.
///
/// Anthropic rate-limits (HTTP 429) token requests whose User-Agent starts with `claude-code/`
/// or `claude-cli/`; the real Claude Code exchanges its code with a bare axios client. This is
/// that client's, so a sign-in isn't refused for looking like a third-party app.
const TOKEN_USER_AGENT: &str = "axios/1.7.9";

/// Which Anthropic sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A Claude subscription sign-in, used with the Messages API.
    Subscription,
    /// An Anthropic Console sign-in that creates an API key.
    Console,
}

impl Mode {
    /// The approval page for this mode.
    pub fn auth_url(self, config: &AnthropicSignInConfig) -> &str {
        match self {
            Self::Subscription => &config.subscription_auth_url,
            Self::Console => &config.console_auth_url,
        }
    }
}

/// Where the sign-in talks to: Anthropic, or a test server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicSignInConfig {
    /// The subscription approval page.
    pub subscription_auth_url: String,
    /// The Console approval page.
    pub console_auth_url: String,
    /// The token endpoint (code exchange and renewal).
    pub token_url: String,
    /// The Console's API key creation endpoint.
    pub api_key_url: String,
    /// The revocation endpoint.
    pub revoke_url: String,
    /// Claude Code's public client id.
    pub client_id: String,
    /// Where the browser is sent after approving.
    pub redirect_uri: String,
    /// What the sign-in asks to do.
    pub scopes: String,
    /// How long one HTTP request may take.
    pub timeout: Duration,
}

impl Default for AnthropicSignInConfig {
    fn default() -> Self {
        Self {
            subscription_auth_url: SUBSCRIPTION_AUTH_URL.into(),
            console_auth_url: CONSOLE_AUTH_URL.into(),
            token_url: TOKEN_URL.into(),
            api_key_url: API_KEY_URL.into(),
            revoke_url: REVOKE_URL.into(),
            client_id: CLIENT_ID.into(),
            redirect_uri: REDIRECT_URI.into(),
            scopes: SCOPES.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// Starts Anthropic sign-ins.
#[derive(Debug, Clone)]
pub struct AnthropicSignIn {
    config: AnthropicSignInConfig,
    client: reqwest::Client,
}

impl AnthropicSignIn {
    /// A sign-in against `config`.
    pub fn new(config: AnthropicSignInConfig) -> Result<Self, SignInError> {
        let client = client(&config)?;
        Ok(Self { config, client })
    }

    /// Builds the approval URL and what finishing it needs. No listener is opened: Anthropic
    /// shows the code on its callback page and the user pastes it into [`Pending::finish`].
    pub fn start(&self, mode: Mode) -> Result<(String, Pending), SignInError> {
        let verifier = pkce::verifier().map_err(SignInError::Local)?;
        let state = pkce::verifier().map_err(SignInError::Local)?;
        let challenge = pkce::challenge(&verifier);
        let url = format!(
            "{}?code=true&client_id={}&response_type=code&redirect_uri={}&scope={}\
             &code_challenge={challenge}&code_challenge_method=S256&state={}",
            mode.auth_url(&self.config),
            encode(&self.config.client_id),
            encode(&self.config.redirect_uri),
            encode(&self.config.scopes),
            encode(&state),
        );
        let pending = Pending { mode, verifier, state, config: self.config.clone(), client: self.client.clone() };
        Ok((url, pending))
    }
}

/// A sign-in waiting for the user to paste the code Anthropic showed.
///
/// Dropping it forgets it; the verifier and state are zeroised.
pub struct Pending {
    mode: Mode,
    verifier: Zeroizing<String>,
    state: Zeroizing<String>,
    config: AnthropicSignInConfig,
    client: reqwest::Client,
}

impl fmt::Debug for Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pending").field("mode", &self.mode).finish_non_exhaustive()
    }
}

impl Pending {
    /// Which sign-in this is.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Takes the pasted code (as shown: `code` or `code#state`) and turns it into a credential:
    ///
    /// * a subscription sign-in gives a [`Credential::BearerToken`] with its expiry and refresh
    ///   token;
    /// * a Console sign-in gives a [`Credential::ApiKey`], the permanent key it created.
    ///
    /// Every error is in words for the user, and never contains the code, verifier or a token.
    pub async fn finish(self, pasted: &str) -> Result<Credential, SignInError> {
        let (code, state) = match pasted.trim().split_once('#') {
            Some((code, state)) => (code.trim(), Some(state.trim())),
            None => (pasted.trim(), None),
        };
        if code.is_empty() {
            return Err(SignInError::Denied("paste the authorization code Anthropic showed".into()));
        }
        if let Some(state) = state {
            if state != self.state.as_str() {
                return Err(SignInError::Denied("that code is from another sign-in; start this one again".into()));
            }
        }
        let body = Zeroizing::new(
            json!({
                "code": code,
                "state": self.state.as_str(),
                "grant_type": "authorization_code",
                "client_id": self.config.client_id,
                "redirect_uri": self.config.redirect_uri,
                "code_verifier": self.verifier.as_str(),
            })
            .to_string(),
        );
        let (status, value) = post(&self.client, &self.config.token_url, Some(body.as_bytes()), "application/json")
            .await
            .map_err(SignInError::Network)?;
        if status != 200 {
            return Err(SignInError::Exchange(match rate_limited(status) {
                Some(words) => words.to_string(),
                None => format!("HTTP {status}: {}", self.describe(&value, &[code])),
            }));
        }
        let access = field(&value, "access_token")
            .ok_or_else(|| SignInError::Exchange("the answer had no access token".into()))?;
        let expires_at =
            value["expires_in"].as_u64().map(|secs| Timestamp(now_ms().saturating_add(secs.saturating_mul(1000))));
        match self.mode {
            Mode::Subscription => {
                let refresh = field(&value, "refresh_token")
                    .ok_or_else(|| SignInError::Exchange("the answer had no refresh token; sign in again".into()))?;
                Ok(Credential::BearerToken {
                    token: Secret::new(access),
                    expires_at,
                    refresh: Some(Secret::new(refresh)),
                })
            }
            Mode::Console => {
                let key = self.create_api_key(&access).await?;
                Ok(Credential::ApiKey(key))
            }
        }
    }

    /// The Console flow's last step: the temporary OAuth token becomes a permanent API key.
    async fn create_api_key(&self, access: &str) -> Result<Secret, SignInError> {
        let response = self
            .client
            .post(&self.config.api_key_url)
            .header("content-type", "application/json")
            .header("user-agent", TOKEN_USER_AGENT)
            .header("authorization", format!("Bearer {access}"))
            .send()
            .await
            .map_err(|err| SignInError::Network(describe(&err)))?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.map_err(|err| SignInError::Network(describe(&err)))?;
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status != 200 {
            return Err(SignInError::Exchange(match rate_limited(status) {
                Some(words) => words.to_string(),
                None => format!("the API key couldn't be created: HTTP {status}: {}", self.describe(&value, &[access])),
            }));
        }
        field(&value, "raw_key")
            .map(Secret::new)
            .ok_or_else(|| SignInError::Exchange("the answer had no API key".into()))
    }

    /// A provider's error message, short, without control characters, and without secrets.
    fn describe(&self, value: &Value, secrets: &[&str]) -> String {
        let message = error_message(value).unwrap_or_else(|| "no details".into());
        printable(&message, secrets)
    }
}

/// Renews and revokes Anthropic sign-in tokens (D-089): a refresh token grant, and RFC 7009's
/// revocation with the token's hint.
#[derive(Debug, Clone)]
pub struct AnthropicIssuer {
    config: AnthropicSignInConfig,
    client: reqwest::Client,
}

impl AnthropicIssuer {
    /// An issuer against `config`.
    pub fn new(config: AnthropicSignInConfig) -> Result<Self, SignInError> {
        let client = client(&config)?;
        Ok(Self { config, client })
    }
}

#[async_trait]
impl TokenIssuer for AnthropicIssuer {
    fn provider(&self) -> ProviderId {
        ProviderId::new(PROVIDER)
    }

    async fn renew(&self, refresh: &Secret) -> Result<Renewed, RenewError> {
        let body = Zeroizing::new(
            json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh.expose(),
                "client_id": self.config.client_id,
            })
            .to_string(),
        );
        let (status, value, retry_after) =
            post_once(&self.client, &self.config.token_url, Some(body.as_bytes()), "application/json")
                .await
                .map_err(|err| format!("couldn't reach Anthropic: {err}"))?;
        if status != 200 {
            if let Some(words) = rate_limited(status) {
                return Err(RenewError::RateLimited { retry_after, why: words.to_string() });
            }
            return Err(RenewError::Failed(printable(
                &format!(
                    "Anthropic refused: HTTP {status}: {}",
                    error_message(&value).unwrap_or_else(|| "no details".into())
                ),
                &[refresh.expose()],
            )));
        }
        let token = field(&value, "access_token").ok_or_else(|| "the answer had no access token".to_string())?;
        let expires_at =
            value["expires_in"].as_u64().map(|secs| Timestamp(now_ms().saturating_add(secs.saturating_mul(1000))));
        let rotated = field(&value, "refresh_token").map(Secret::new);
        Ok(Renewed { token: Secret::new(token), expires_at, refresh: rotated })
    }

    async fn revoke(&self, token: &Secret, kind: TokenKind) -> Result<(), String> {
        let hint = match kind {
            TokenKind::Access => "access_token",
            TokenKind::Refresh => "refresh_token",
        };
        let body = format!(
            "client_id={}&token={}&token_type_hint={hint}",
            encode(&self.config.client_id),
            encode(token.expose()),
        );
        let (status, value) =
            post(&self.client, &self.config.revoke_url, Some(body.as_bytes()), "application/x-www-form-urlencoded")
                .await
                .map_err(|err| format!("couldn't reach Anthropic: {err}"))?;
        if (200..300).contains(&status) {
            return Ok(());
        }
        if let Some(words) = rate_limited(status) {
            return Err(words.to_string());
        }
        Err(printable(
            &format!(
                "Anthropic answered HTTP {status}: {}",
                error_message(&value).unwrap_or_else(|| "no details".into())
            ),
            &[token.expose()],
        ))
    }
}

fn client(config: &AnthropicSignInConfig) -> Result<reqwest::Client, SignInError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(config.timeout)
        .user_agent(concat!("breacher/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| SignInError::Network(err.to_string()))
}

/// A POST, tried again when rate limited (HTTP 429), since the provider processed nothing: the
/// same code or token stays usable. Returns the status and the JSON body.
async fn post(
    client: &reqwest::Client,
    url: &str,
    body: Option<&[u8]>,
    content_type: &str,
) -> Result<(u16, Value), String> {
    let mut tries = 0;
    loop {
        let (status, value, retry_after) = post_once(client, url, body, content_type).await?;
        tries += 1;
        if status != 429 || tries >= RATE_LIMIT_TRIES {
            return Ok((status, value));
        }
        tokio::time::sleep(rate_limit_wait(tries, retry_after)).await;
    }
}

/// One POST, with the token endpoint's User-Agent. Returns the status, the JSON body (Null when it
/// isn't JSON) and the provider's `Retry-After`.
async fn post_once(
    client: &reqwest::Client,
    url: &str,
    body: Option<&[u8]>,
    content_type: &str,
) -> Result<(u16, Value, Option<Duration>), String> {
    let mut request = client
        .post(url)
        .header("content-type", content_type)
        .header("user-agent", TOKEN_USER_AGENT)
        .header("accept", "application/json");
    if let Some(body) = body {
        request = request.body(body.to_vec());
    }
    let response = request.send().await.map_err(|err| describe(&err))?;
    let status = response.status().as_u16();
    let retry_after = retry_after(response.headers());
    let bytes = response.bytes().await.map_err(|err| describe(&err))?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), retry_after))
}

/// The provider's `Retry-After`, in seconds (an HTTP date is ignored: the backoff applies).
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers.get("retry-after")?.to_str().ok()?.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// A rate limit in words: whose it is, so it isn't mistaken for Breacher's own.
fn rate_limited(status: u16) -> Option<&'static str> {
    (status == 429).then_some("Anthropic is rate limiting this request (HTTP 429); wait a minute and try again")
}

/// A non-empty string field.
fn field(value: &Value, name: &str) -> Option<String> {
    value[name].as_str().filter(|text| !text.is_empty()).map(str::to_string)
}

/// The provider's error message, whichever of its shapes the answer uses.
fn error_message(value: &Value) -> Option<String> {
    value["error"]["message"]
        .as_str()
        .or_else(|| value["error_description"].as_str())
        .or_else(|| value["error"].as_str())
        .or_else(|| value["message"].as_str())
        .map(str::to_string)
}

/// Percent-encodes a query value.
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Short, free of control characters, and never containing one of `secrets`.
fn printable(text: &str, secrets: &[&str]) -> String {
    let mut text = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            text = text.replace(secret, "[redacted]");
        }
    }
    text.chars().take(200).map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// A reqwest error and its causes. The request body (code, verifier, token) is never part of it.
fn describe(err: &reqwest::Error) -> String {
    let mut message = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// One request a mock server received.
    #[derive(Debug, Clone)]
    struct Seen {
        path: String,
        body: String,
    }

    /// A one-shot-per-route HTTP server: answers each request with its route's status and body,
    /// and records what it received.
    async fn mock(routes: Vec<(&'static str, u16, &'static str)>) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            for (path, status, body) in routes {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let n = stream.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..n]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                        let length: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        if rest.len() >= length {
                            record.lock().unwrap().push(Seen { path: path.into(), body: rest[..length].to_string() });
                            break;
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://127.0.0.1:{port}"), seen)
    }

    fn config(base: &str) -> AnthropicSignInConfig {
        AnthropicSignInConfig {
            subscription_auth_url: format!("{base}/subscription/authorize"),
            console_auth_url: format!("{base}/console/authorize"),
            token_url: format!("{base}/v1/oauth/token"),
            api_key_url: format!("{base}/api/oauth/claude_cli/create_api_key"),
            revoke_url: format!("{base}/v1/oauth/revoke"),
            timeout: Duration::from_secs(5),
            ..AnthropicSignInConfig::default()
        }
    }

    fn code_for(pending: &Pending) -> String {
        format!("the-code-42#{}", pending.state.as_str())
    }

    #[tokio::test]
    async fn the_auth_url_carries_the_client_pkce_and_state() {
        let sign_in = AnthropicSignIn::new(AnthropicSignInConfig::default()).unwrap();
        let (url, pending) = sign_in.start(Mode::Subscription).unwrap();
        assert!(url.starts_with("https://claude.com/cai/oauth/authorize?code=true&client_id="), "{url}");
        assert!(url.contains("code_challenge_method=S256"), "{url}");
        assert!(url.contains("redirect_uri=https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback"), "{url}");
        let challenge = url.split("code_challenge=").nth(1).unwrap().split('&').next().unwrap();
        assert_eq!(challenge, pkce::challenge(&pending.verifier));
        let state = url.split("state=").nth(1).unwrap();
        assert_eq!(state, pending.state.as_str());
        assert_ne!(state, pending.verifier.as_str(), "state is its own secret, not the verifier");
        assert!(!url.contains(pending.verifier.as_str()), "the verifier never leaves before the exchange");

        let (_url, console) = sign_in.start(Mode::Console).unwrap();
        assert_eq!(console.mode(), Mode::Console);
    }

    #[tokio::test]
    async fn the_subscription_flow_stores_a_renewable_token() {
        let (base, seen) = mock(vec![(
            "/v1/oauth/token",
            200,
            r#"{"access_token":"sk-ant-oat-subscription-access","refresh_token":"sk-ant-ort-refresh-1","expires_in":3600}"#,
        )])
        .await;
        let sign_in = AnthropicSignIn::new(config(&base)).unwrap();
        let (_url, pending) = sign_in.start(Mode::Subscription).unwrap();
        let state = pending.state.as_str().to_string();
        let code = code_for(&pending);
        let credential = pending.finish(&code).await.unwrap();
        let Credential::BearerToken { token, expires_at, refresh } = credential else { panic!("a bearer token") };
        assert_eq!(token.expose(), "sk-ant-oat-subscription-access");
        assert!(expires_at.is_some_and(|at| at.0 > now_ms()), "it expires in the future");
        assert_eq!(refresh.unwrap().expose(), "sk-ant-ort-refresh-1");

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        let body: Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(body["code"], "the-code-42");
        assert_eq!(body["grant_type"], "authorization_code");
        assert_eq!(body["redirect_uri"], REDIRECT_URI);
        assert_eq!(body["client_id"], CLIENT_ID);
        assert_eq!(body["state"], state);
    }

    #[tokio::test]
    async fn the_console_flow_creates_an_api_key() {
        let (base, seen) = mock(vec![
            (
                "/v1/oauth/token",
                200,
                r#"{"access_token":"temporary-oauth-token","refresh_token":"r","expires_in":3600}"#,
            ),
            ("/api/oauth/claude_cli/create_api_key", 200, r#"{"raw_key":"sk-ant-api03-created-key"}"#),
        ])
        .await;
        let sign_in = AnthropicSignIn::new(config(&base)).unwrap();
        let (_url, pending) = sign_in.start(Mode::Console).unwrap();
        let credential = pending.finish("a-code").await.unwrap();
        assert_eq!(credential, Credential::ApiKey(Secret::new("sk-ant-api03-created-key")));
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[1].path, "/api/oauth/claude_cli/create_api_key");
    }

    #[tokio::test]
    async fn a_code_from_another_sign_in_is_refused() {
        let sign_in = AnthropicSignIn::new(AnthropicSignInConfig::default()).unwrap();
        let (_url, pending) = sign_in.start(Mode::Subscription).unwrap();
        let err = pending.finish("code#a-different-state").await.unwrap_err();
        assert_eq!(err, SignInError::Denied("that code is from another sign-in; start this one again".into()));
    }

    #[tokio::test]
    async fn a_rate_limited_exchange_is_tried_again() {
        let (base, seen) = mock(vec![
            ("/v1/oauth/token", 429, r#"{"type":"error","error":{"type":"rate_limit_error"}}"#),
            ("/v1/oauth/token", 200, r#"{"access_token":"after-the-wait","refresh_token":"r","expires_in":3600}"#),
        ])
        .await;
        let sign_in = AnthropicSignIn::new(config(&base)).unwrap();
        let (_url, pending) = sign_in.start(Mode::Subscription).unwrap();
        let credential = pending.finish("the-code").await.unwrap();
        let Credential::BearerToken { token, .. } = credential else { panic!("a bearer token") };
        assert_eq!(token.expose(), "after-the-wait");
        assert_eq!(seen.lock().unwrap().len(), 2, "the code was sent twice, the first time refused");
    }

    #[tokio::test]
    async fn a_refused_exchange_is_an_error_without_the_code() {
        let (base, _) = mock(vec![(
            "/v1/oauth/token",
            400,
            r#"{"type":"error","error":{"type":"invalid_grant","message":"Invalid code"}}"#,
        )])
        .await;
        let sign_in = AnthropicSignIn::new(config(&base)).unwrap();
        let (_url, pending) = sign_in.start(Mode::Subscription).unwrap();
        let err = pending.finish("secret-code-99").await.unwrap_err();
        assert_eq!(err, SignInError::Exchange("HTTP 400: Invalid code".into()));
        assert!(!err.to_string().contains("secret-code-99"));
    }

    #[tokio::test]
    async fn an_empty_code_is_refused_before_any_request() {
        let sign_in = AnthropicSignIn::new(AnthropicSignInConfig::default()).unwrap();
        let (_url, pending) = sign_in.start(Mode::Subscription).unwrap();
        assert!(matches!(pending.finish("  ").await, Err(SignInError::Denied(_))));
    }

    #[tokio::test]
    async fn the_issuer_renews_with_the_refresh_grant() {
        let (base, seen) = mock(vec![(
            "/v1/oauth/token",
            200,
            r#"{"access_token":"fresh-access","refresh_token":"rotated-refresh","expires_in":3600}"#,
        )])
        .await;
        let issuer = AnthropicIssuer::new(config(&base)).unwrap();
        assert_eq!(issuer.provider(), ProviderId::new(PROVIDER));
        let renewed = issuer.renew(&Secret::new("old-refresh")).await.unwrap();
        assert_eq!(renewed.token.expose(), "fresh-access");
        assert!(renewed.expires_at.is_some());
        assert_eq!(renewed.refresh.unwrap().expose(), "rotated-refresh");
        let body: Value = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
        assert_eq!(body["grant_type"], "refresh_token");
        assert_eq!(body["refresh_token"], "old-refresh");
        assert_eq!(body["client_id"], CLIENT_ID);
    }

    #[tokio::test]
    async fn the_issuer_revokes_with_the_kind_as_hint() {
        let (base, seen) = mock(vec![
            ("/v1/oauth/revoke", 200, "{}"),
            ("/v1/oauth/revoke", 400, r#"{"error":"invalid_request","error_description":"bad token"}"#),
        ])
        .await;
        let issuer = AnthropicIssuer::new(config(&base)).unwrap();
        issuer.revoke(&Secret::new("refresh-secret"), TokenKind::Refresh).await.unwrap();
        let err = issuer.revoke(&Secret::new("access-secret"), TokenKind::Access).await.unwrap_err();
        assert!(err.contains("HTTP 400") && err.contains("bad token"), "{err}");
        let seen = seen.lock().unwrap().clone();
        assert!(seen[0].body.contains("token_type_hint=refresh_token"), "{}", seen[0].body);
        assert!(seen[0].body.contains("token=refresh-secret"), "{}", seen[0].body);
        assert!(seen[1].body.contains("token_type_hint=access_token"), "{}", seen[1].body);
        assert!(!err.contains("access-secret"));
    }

    #[tokio::test]
    async fn a_failed_renewal_says_so_without_the_refresh_token() {
        let (base, _) = mock(vec![(
            "/v1/oauth/token",
            400,
            r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#,
        )])
        .await;
        let issuer = AnthropicIssuer::new(config(&base)).unwrap();
        let err = issuer.renew(&Secret::new("my-refresh-token")).await.unwrap_err().to_string();
        assert!(err.contains("Refresh token expired"), "{err}");
        assert!(!err.contains("my-refresh-token"), "{err}");
    }

    /// The accounts lock is held while the issuer is asked, so it never waits a rate limit out.
    #[tokio::test]
    async fn a_rate_limited_renewal_is_reported_at_once_with_the_wait_asked_for() {
        let (base, seen) =
            mock(vec![("/v1/oauth/token", 429, r#"{"type":"error","error":{"type":"rate_limit_error"}}"#)]).await;
        let issuer = AnthropicIssuer::new(config(&base)).unwrap();
        let err = issuer.renew(&Secret::new("my-refresh-token")).await.unwrap_err();
        assert!(matches!(&err, RenewError::RateLimited { retry_after: Some(Duration::ZERO), .. }), "{err:?}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn debug_shows_neither_verifier_nor_state() {
        let sign_in = AnthropicSignIn::new(AnthropicSignInConfig::default()).unwrap();
        let (_, pending) = sign_in.start(Mode::Subscription).unwrap();
        let shown = format!("{pending:?} {sign_in:?}");
        assert!(!shown.contains(pending.verifier.as_str()), "{shown}");
        assert!(!shown.contains(pending.state.as_str()), "{shown}");
    }
}
