use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::{distributions::Alphanumeric, Rng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use urlencoding::{decode, encode};

/// Who signs people in. Stored next to the tokens, which are worthless to any other issuer.
pub const ISSUER: &str = "https://id.polyhaven.com";
const CLIENT_ID: &str = "phase";
/// What the access token is for: admin's PHASE API. Without it the issuer hands out an opaque
/// token that admin cannot verify.
const RESOURCE: &str = "https://admin.polyhaven.com/api/phase";
const SCOPE: &str = "openid profile email offline_access";
const AUTH_CALLBACK_BIND_ADDR: &str = "127.0.0.1:45873";
const AUTH_CALLBACK_URL: &str = "http://127.0.0.1:45873/callback";
const AUTH_CALLBACK_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedInIdentity {
    pub name: String,
    pub user_id: String,
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserLogin {
    pub auth_url: String,
    pub redirect_uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationRequest {
    pub login: BrowserLogin,
    code_verifier: String,
    state: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[allow(dead_code)]
    token_type: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

pub fn authorization_url() -> String {
    format!("{ISSUER}/api/auth/oauth2/authorize")
}

pub fn token_url() -> String {
    format!("{ISSUER}/api/auth/oauth2/token")
}

pub fn callback_url() -> &'static str {
    AUTH_CALLBACK_URL
}

pub fn userinfo_url() -> String {
    format!("{ISSUER}/api/auth/oauth2/userinfo")
}

pub fn phase_api_base_url() -> &'static str {
    #[cfg(debug_assertions)]
    {
        "http://localhost:3001/"
    }
    #[cfg(not(debug_assertions))]
    {
        "https://admin.polyhaven.com/"
    }
}

pub fn now_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub fn start_pkce_authorization() -> AuthorizationRequest {
    let code_verifier = random_url_safe_string(64);
    let state = random_url_safe_string(32);
    let auth_url = build_authorization_url(&code_verifier, &state, callback_url());
    AuthorizationRequest {
        login: BrowserLogin {
            auth_url,
            redirect_uri: callback_url().to_string(),
        },
        code_verifier,
        state,
    }
}

pub fn login_with_pkce<F>(on_login_ready: F) -> Result<AuthTokens>
where
    F: FnOnce(&BrowserLogin),
{
    let listener = TcpListener::bind(AUTH_CALLBACK_BIND_ADDR).with_context(|| {
        format!("starting localhost login callback listener at {AUTH_CALLBACK_BIND_ADDR}")
    })?;
    listener
        .set_nonblocking(true)
        .context("configuring localhost login callback listener")?;

    let request = start_pkce_authorization();
    on_login_ready(&request.login);

    let code = wait_for_authorization_code(&listener, &request.state, AUTH_CALLBACK_TIMEOUT)?;
    exchange_authorization_code(&code, &request.code_verifier, callback_url())
}

pub fn exchange_authorization_code(
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> Result<AuthTokens> {
    let client = client()?;
    let resp = client
        .post(token_url())
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("resource", RESOURCE),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", code_verifier),
        ])
        .send()
        .context("exchanging the authorization code")?;

    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!(
            "Authentication required: authorization code exchange failed {status}: {text}"
        ));
    }

    let token: TokenResponse =
        serde_json::from_str(&text).context("parsing the authorization token")?;
    Ok(tokens_from_response(token, now_unix_seconds())?)
}

pub fn refresh_access_token(refresh_token: &str) -> Result<AuthTokens> {
    let client = client()?;
    let resp = client
        .post(token_url())
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", CLIENT_ID),
            ("resource", RESOURCE),
            ("refresh_token", refresh_token),
        ])
        .send()
        .context("refreshing the access token")?;

    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(token_endpoint_error(
            "token refresh",
            status.as_u16(),
            &text,
        ));
    }

    let token: TokenResponse =
        serde_json::from_str(&text).context("parsing the refresh token")?;
    let mut tokens = tokens_from_response(token, now_unix_seconds())?;
    if tokens.refresh_token.is_empty() {
        tokens.refresh_token = refresh_token.to_string();
    }
    Ok(tokens)
}

/// Credentials shared by the UI thread and every background worker.
///
/// Two locks on purpose: `tokens` is only ever held for a moment (so the UI
/// thread never stalls on it), while `refreshing` is held for the length of a
/// refresh request to guarantee that only one is ever in flight.
#[derive(Debug)]
pub struct TokenState {
    /// Also held while the config file is written, so that an older copy of the
    /// credentials can never be saved over a newer one.
    tokens: Mutex<AuthTokens>,
    refreshing: Mutex<()>,
    /// The config file a refresh saves to. `None` keeps the credentials in memory.
    config_path: Option<PathBuf>,
}

pub type SharedTokens = std::sync::Arc<TokenState>;

pub fn shared_tokens(
    config: &crate::config::Config,
    config_path: Option<PathBuf>,
) -> SharedTokens {
    std::sync::Arc::new(TokenState {
        tokens: Mutex::new(tokens_in(config)),
        refreshing: Mutex::new(()),
        config_path,
    })
}

impl TokenState {
    fn lock(&self) -> std::sync::MutexGuard<'_, AuthTokens> {
        self.tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn read(&self) -> AuthTokens {
        self.lock().clone()
    }

    /// Replace the stored credentials after a login.
    pub fn set(&self, tokens: &AuthTokens) {
        *self.lock() = tokens.clone();
    }

    /// Copy the current credentials into `config`. Returns whether they had changed.
    pub fn copy_to(&self, config: &mut crate::config::Config) -> bool {
        let tokens = self.lock();
        let changed = *tokens != tokens_in(config);
        if changed {
            apply_tokens(config, &tokens);
        }
        changed
    }

    /// Save `config` with the current credentials in it, whatever it held before.
    pub fn save_config(&self, config: &mut crate::config::Config) -> Result<()> {
        let tokens = self.lock();
        apply_tokens(config, &tokens);
        crate::config::save(config)
    }

    /// Take on what refreshing with `spent` returned, and return what to use from now on.
    ///
    /// Saved before anyone uses it: `spent` is dead, so losing its replacement to a crash or a
    /// failed request would sign the user out.
    fn replace(&self, spent: &str, refreshed: AuthTokens) -> AuthTokens {
        let mut tokens = self.lock();
        if tokens.refresh_token != spent {
            // A login finished while the refresh was in flight; it wins.
            return tokens.clone();
        }
        if let Some(path) = &self.config_path {
            if let Err(err) = crate::config::save_tokens(path, &refreshed) {
                log::error!("Saving the refreshed login failed: {err:#}");
            }
        }
        *tokens = refreshed.clone();
        refreshed
    }

    /// A stored access token that is neither expired nor the one admin just `rejected`.
    fn usable_access_token(&self, rejected: Option<&str>) -> Option<String> {
        let tokens = self.read();
        (!tokens.access_token.trim().is_empty()
            && !access_token_expired(tokens.expires_at, now_unix_seconds())
            && rejected != Some(tokens.access_token.as_str()))
        .then_some(tokens.access_token)
    }

    /// Get a usable access token, refreshing once if there is none.
    ///
    /// Workers used to each hold their own copy of the credentials and refresh
    /// independently, so an expiry made every in-flight fetch fire its own refresh
    /// with the same refresh token — which the issuer can read as token reuse, and which
    /// let a stale token overwrite a fresh one. Here the first caller takes the
    /// `refreshing` lock and everyone else queues behind it, then re-checks and
    /// reuses the token that caller fetched.
    fn access_token(
        &self,
        rejected: Option<&str>,
        refresh: &impl Fn(&str) -> Result<AuthTokens>,
    ) -> Result<String> {
        if let Some(token) = self.usable_access_token(rejected) {
            return Ok(token);
        }

        let _refreshing = self
            .refreshing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Someone else may have refreshed while we waited for the lock.
        if let Some(token) = self.usable_access_token(rejected) {
            return Ok(token);
        }

        let refresh_token = self.read().refresh_token;
        if refresh_token.trim().is_empty() {
            return Err(anyhow!("{AUTH_REQUIRED}: please log in"));
        }

        let refreshed = refresh(&refresh_token)?;
        Ok(self.replace(&refresh_token, refreshed).access_token)
    }

    fn call<T>(
        &self,
        refresh: impl Fn(&str) -> Result<AuthTokens>,
        request: impl Fn(&str) -> Result<T>,
    ) -> Result<T> {
        let token = self.access_token(None, &refresh)?;
        match request(&token) {
            Err(err) if err.is::<TokenRejected>() => log::info!("{err}; refreshing the login"),
            result => return result,
        }
        let token = self.access_token(Some(&token), &refresh)?;
        request(&token).map_err(|err| match err.is::<TokenRejected>() {
            true => anyhow!("{AUTH_REQUIRED}: {err}"),
            false => err,
        })
    }
}

/// Call admin's API with a usable access token.
///
/// When admin answers 401 the token is refreshed and the call made once more; a second 401 is
/// an "Authentication required" error, which opens the login prompt.
pub fn with_access_token<T>(
    shared: &TokenState,
    request: impl Fn(&str) -> Result<T>,
) -> Result<T> {
    shared.call(refresh_access_token, request)
}

/// Admin answered 401: it does not accept the access token.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TokenRejected(String);

/// The error for a non-2xx answer from admin's PHASE API.
pub fn api_error(api: &str, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    let message = format!("{api} error {status}: {body}");
    if status == reqwest::StatusCode::UNAUTHORIZED {
        TokenRejected(message).into()
    } else {
        anyhow!(message)
    }
}

/// Access tokens are treated as expired slightly early so a request can't be
/// sent with a token that dies in flight.
const TOKEN_EXPIRY_BUFFER_SECONDS: u64 = 60;

pub fn access_token_expired(expires_at: Option<u64>, now: u64) -> bool {
    match expires_at {
        Some(expires_at) => expires_at <= now + TOKEN_EXPIRY_BUFFER_SECONDS,
        None => true,
    }
}

#[derive(Debug, Default, Deserialize)]
struct TokenErrorResponse {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

/// Build the error for a non-2xx token-endpoint response.
///
/// Only a genuinely rejected grant means the stored credential is dead and the
/// user has to log in again — those get the "Authentication required" prefix
/// that opens the login prompt. Rate limits and outages are transient, so
/// they surface as an ordinary error and the next refresh simply retries.
fn token_endpoint_error(context: &str, status: u16, body: &str) -> anyhow::Error {
    let parsed: TokenErrorResponse = serde_json::from_str(body).unwrap_or_default();
    let detail = parsed
        .error_description
        .as_deref()
        .or(parsed.error.as_deref())
        .unwrap_or(body);
    if is_permanent_grant_failure(status, parsed.error.as_deref()) {
        anyhow!("Authentication required: {context} rejected ({status}): {detail}")
    } else {
        anyhow!("{context} failed ({status}): {detail}")
    }
}

/// Whether a token-endpoint failure means the credential itself is dead
/// (re-login required) rather than something worth retrying.
fn is_permanent_grant_failure(status: u16, error_code: Option<&str>) -> bool {
    // Rate limiting and server errors are always transient.
    if status == 429 || status >= 500 {
        return false;
    }
    match error_code {
        Some("invalid_grant") | Some("invalid_client") | Some("unauthorized_client") => true,
        // A rejection without a code we recognise still means the credential
        // was refused; anything else (e.g. a malformed request) is not fixed by
        // logging in again, so don't nag the user about it.
        _ => status == 401 || status == 403,
    }
}

fn tokens_in(config: &crate::config::Config) -> AuthTokens {
    AuthTokens {
        access_token: config.auth_access_token.clone(),
        refresh_token: config.auth_refresh_token.clone(),
        expires_at: config.auth_expires_at,
    }
}

/// Sign out of any other issuer. Tokens saved before PHASE recorded one are Auth0's.
pub fn forget_foreign_tokens(config: &mut crate::config::Config) {
    if config.auth_issuer != ISSUER {
        config.auth_access_token.clear();
        config.auth_refresh_token.clear();
        config.auth_expires_at = None;
    }
}

pub fn apply_tokens(config: &mut crate::config::Config, tokens: &AuthTokens) {
    config.auth_issuer = ISSUER.to_string();
    config.auth_access_token = tokens.access_token.clone();
    config.auth_refresh_token = tokens.refresh_token.clone();
    config.auth_expires_at = tokens.expires_at;
}

const ROLE_CLAIMS: &[&str] = &[
    "role",
    "roles",
    "https://admin.polyhaven.com/role",
    "https://admin.polyhaven.com/roles",
    "https://polyhaven.com/role",
    "https://polyhaven.com/roles",
];

/// An email address is shown as just its local part; anything else is used
/// as-is.
fn display_name_from(value: &str) -> String {
    match value.split_once('@') {
        Some((local, _)) => local.to_string(),
        None => value.to_string(),
    }
}

/// The signed-in user as described by the access token's own claims.
///
/// Needs no network, but an access token minted for a custom API audience
/// often carries no name claim — then the name falls back to the raw user id,
/// which is why `fetch_logged_in_identity` is used to improve on it.
pub fn logged_in_identity(access_token: &str) -> Option<LoggedInIdentity> {
    let claims = decode_jwt_claims(access_token)?;
    let user_id = claim_string(&claims, &["sub"]).unwrap_or_else(|| "Unknown".to_string());
    let name = claim_string(
        &claims,
        &[
            "name",
            "preferred_username",
            "nickname",
            "email",
            "given_name",
        ],
    )
    .map(|value| display_name_from(&value))
    .unwrap_or_else(|| user_id.clone());
    let role = claim_string(&claims, ROLE_CLAIMS).unwrap_or_else(|| "Unknown".to_string());
    Some(LoggedInIdentity {
        name,
        user_id,
        role,
    })
}

#[derive(Debug, Deserialize)]
struct UserInfoResponse {
    sub: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    nickname: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

/// Look up the signed-in user's display name from the issuer.
///
/// Our access tokens are minted for the PHASE API audience, so this can come
/// back 401 depending on how the token was issued — in which case the caller
/// keeps the name decoded from the token's own claims. That is a missing
/// display name, *not* a dead session, so the error deliberately avoids the
/// "Authentication required" prefix that opens the login prompt.
///
/// This makes a network request: call it off the UI thread.
pub fn fetch_logged_in_identity(access_token: &str) -> Result<LoggedInIdentity> {
    let client = client()?;
    let resp = client
        .get(userinfo_url())
        .bearer_auth(access_token)
        .send()
        .context("fetching userinfo")?;

    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!("userinfo request failed {status}: {text}"));
    }

    let userinfo: UserInfoResponse =
        serde_json::from_str(&text).context("parsing the userinfo response")?;
    let name = first_non_empty_text(&[
        userinfo.name.as_deref(),
        userinfo.preferred_username.as_deref(),
        userinfo.nickname.as_deref(),
        userinfo.email.as_deref(),
    ])
    .map(|value| display_name_from(&value))
    .unwrap_or_else(|| userinfo.sub.clone());
    // The role only ever comes from the access token's claims; /userinfo does
    // not carry it.
    let role = decode_jwt_claims(access_token)
        .as_ref()
        .and_then(|claims| claim_string(claims, ROLE_CLAIMS))
        .unwrap_or_else(|| "Unknown".to_string());
    Ok(LoggedInIdentity {
        name,
        user_id: userinfo.sub,
        role,
    })
}

fn first_non_empty_text(values: &[Option<&str>]) -> Option<String> {
    values
        .iter()
        .flatten()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .map(ToString::to_string)
}

/// Starts every error that only a new login can fix.
pub const AUTH_REQUIRED: &str = "Authentication required";

pub fn is_auth_required_error(message: &str) -> bool {
    message.starts_with(AUTH_REQUIRED)
}

pub(crate) fn tokens_from_response(token: TokenResponse, now: u64) -> Result<AuthTokens> {
    if let Some(error) = token.error {
        return Err(anyhow!("{}", token.error_description.unwrap_or(error)));
    }
    if token.access_token.trim().is_empty() {
        return Err(anyhow!("the login response did not include an access token"));
    }
    Ok(AuthTokens {
        access_token: token.access_token,
        refresh_token: token.refresh_token.unwrap_or_default(),
        expires_at: token.expires_in.map(|expires_in| now + expires_in),
    })
}

fn build_authorization_url(code_verifier: &str, state: &str, redirect_uri: &str) -> String {
    let challenge = pkce_challenge(code_verifier);
    format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&resource={}&code_challenge={}&code_challenge_method=S256&state={}",
        authorization_url(),
        encode(CLIENT_ID),
        encode(redirect_uri),
        encode(SCOPE),
        encode(RESOURCE),
        encode(&challenge),
        encode(state),
    )
}

fn pkce_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn random_url_safe_string(len: usize) -> String {
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}

fn wait_for_authorization_code(
    listener: &TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<String> {
    let started_at = Instant::now();
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                return handle_callback_stream(&mut stream, expected_state);
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                if started_at.elapsed() >= timeout {
                    bail!("Authentication required: browser login timed out");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => return Err(err).context("accepting localhost login callback"),
        }
    }
}

fn handle_callback_stream(stream: &mut TcpStream, expected_state: &str) -> Result<String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .context("configuring localhost callback read timeout")?;
    let mut buffer = [0_u8; 4096];
    let len = stream
        .read(&mut buffer)
        .context("reading localhost login callback")?;
    let request = String::from_utf8_lossy(&buffer[..len]);
    let result = parse_callback_request(&request, expected_state);
    let response: String = match &result {
        Ok(_) => success_http_response().to_string(),
        Err(err) => error_http_response(&err.to_string()),
    };
    stream
        .write_all(response.as_bytes())
        .context("writing localhost login callback response")?;
    result
}

fn parse_callback_request(request: &str, expected_state: &str) -> Result<String> {
    let first_line = request
        .lines()
        .next()
        .ok_or_else(|| anyhow!("Authentication required: empty login callback"))?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        bail!("Authentication required: invalid login callback method");
    }

    let (path, query) = target
        .split_once('?')
        .ok_or_else(|| anyhow!("Authentication required: login callback missing query"))?;
    if path != "/callback" {
        bail!("Authentication required: invalid login callback path");
    }

    let params = parse_query(query)?;
    if let Some(error) = params.get("error") {
        let description = params
            .get("error_description")
            .map(String::as_str)
            .unwrap_or(error);
        bail!("Authentication required: login failed: {description}");
    }
    let state = params
        .get("state")
        .ok_or_else(|| anyhow!("Authentication required: login callback missing state"))?;
    if state != expected_state {
        bail!("Authentication required: login state mismatch");
    }
    params
        .get("code")
        .cloned()
        .ok_or_else(|| anyhow!("Authentication required: login callback missing code"))
}

fn parse_query(query: &str) -> Result<std::collections::HashMap<String, String>> {
    let mut params = std::collections::HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.insert(
            decode(key)
                .context("decoding login callback query key")?
                .into_owned(),
            decode(value)
                .context("decoding login callback query value")?
                .into_owned(),
        );
    }
    Ok(params)
}

fn success_http_response() -> &'static str {
    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>PHASE login complete</title><style>body{margin:0;min-height:100vh;display:grid;place-items:center;background:#1a1a1a;color:#eee;font:16px/1.5 system-ui,-apple-system,Segoe UI,Roboto,sans-serif}main{max-width:30rem;padding:2rem 2.25rem;border:1px solid rgba(238,238,238,.12);border-radius:16px;background:rgba(26,26,26,.96);box-shadow:0 18px 48px rgba(0,0,0,.35)}h1{margin:0 0 .5rem;color:#e14d5b;font-size:1.4rem}p{margin:0;color:#eee}</style></head><body><main><h1>PHASE login complete</h1><p>You can close this tab and return to <strong>PHASE</strong>.</p></main></body></html>"
}

fn error_http_response(message: &str) -> String {
    format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>PHASE login failed</title><style>body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#1a1a1a;color:#eee;font:16px/1.5 system-ui,-apple-system,Segoe UI,Roboto,sans-serif}}main{{max-width:30rem;padding:2rem 2.25rem;border:1px solid rgba(238,238,238,.12);border-radius:16px;background:rgba(26,26,26,.96);box-shadow:0 18px 48px rgba(0,0,0,.35)}}h1{{margin:0 0 .5rem;color:#dc5050;font-size:1.4rem}}p{{margin:0;color:#eee}}code{{display:block;margin-top:1rem;padding:.85rem 1rem;border-radius:12px;background:rgba(255,255,255,.04);color:#eee;white-space:pre-wrap;word-break:break-word}}</style></head><body><main><h1>PHASE login failed</h1><p>Please try again.</p><code>{}</code></main></body></html>",
        html_escape(message)
    )
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn decode_jwt_claims(access_token: &str) -> Option<serde_json::Value> {
    let mut parts = access_token.split('.');
    parts.next()?;
    let payload = parts.next()?;
    let decoded = URL_SAFE_NO_PAD.decode(payload.as_bytes()).ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn claim_string(claims: &serde_json::Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        let Some(value) = claims.get(key) else {
            continue;
        };
        if let Some(text) = value.as_str() {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(values) = value.as_array() {
            let items: Vec<_> = values
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect();
            if !items.is_empty() {
                return Some(items.join(", "));
            }
        }
    }
    None
}

fn client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("building HTTP client")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    #[test]
    fn pkce_flow_uses_public_phase_client_resource_and_localhost_callback() {
        assert_eq!(ISSUER, "https://id.polyhaven.com");
        assert_eq!(CLIENT_ID, "phase");
        assert_eq!(RESOURCE, "https://admin.polyhaven.com/api/phase");
        assert_eq!(SCOPE, "openid profile email offline_access");
        assert_eq!(
            authorization_url(),
            "https://id.polyhaven.com/api/auth/oauth2/authorize"
        );
        assert_eq!(
            token_url(),
            "https://id.polyhaven.com/api/auth/oauth2/token"
        );
        assert_eq!(callback_url(), "http://127.0.0.1:45873/callback");
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn authorization_url_contains_pkce_and_phase_api_resource() {
        let url = build_authorization_url("verifier", "state value", callback_url());

        assert!(url.starts_with("https://id.polyhaven.com/api/auth/oauth2/authorize?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=phase&"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A45873%2Fcallback"));
        assert!(url.contains("scope=openid%20profile%20email%20offline_access"));
        assert!(url.contains("resource=https%3A%2F%2Fadmin.polyhaven.com%2Fapi%2Fphase"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=state%20value"));
    }

    #[test]
    fn parses_authorization_code_from_callback_request() {
        let request =
            "GET /callback?code=auth-code&state=expected HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";

        assert_eq!(
            parse_callback_request(request, "expected").unwrap(),
            "auth-code"
        );
    }

    #[test]
    fn rejects_callback_with_wrong_state() {
        let request =
            "GET /callback?code=auth-code&state=wrong HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";

        assert!(parse_callback_request(request, "expected")
            .unwrap_err()
            .to_string()
            .contains("state mismatch"));
    }

    #[test]
    fn debug_build_uses_local_phase_backend() {
        assert_eq!(phase_api_base_url(), "http://localhost:3001/");
    }

    #[test]
    fn token_expiry_from_expires_in_is_recorded_as_unix_seconds() {
        let tokens = tokens_from_response(
            TokenResponse {
                access_token: "access".into(),
                refresh_token: Some("refresh".into()),
                expires_in: Some(3600),
                token_type: "Bearer".into(),
                error: None,
                error_description: None,
            },
            10,
        )
        .unwrap();

        assert_eq!(tokens.access_token, "access");
        assert_eq!(tokens.refresh_token, "refresh");
        assert_eq!(tokens.expires_at, Some(3610));
    }

    #[test]
    fn logged_in_identity_prefers_standard_claims_and_role_arrays() {
        let payload = serde_json::json!({
            "name": "Ada Lovelace",
            "email": "ada@example.com",
            "https://admin.polyhaven.com/roles": ["admin", "editor"],
        });
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let token = format!("header.{payload}.signature");

        let identity = logged_in_identity(&token).unwrap();
        assert_eq!(identity.name, "Ada Lovelace");
        assert_eq!(identity.role, "admin, editor");
    }

    #[test]
    fn display_names_drop_the_email_domain() {
        assert_eq!(display_name_from("ada@example.com"), "ada");
        assert_eq!(display_name_from("Ada Lovelace"), "Ada Lovelace");
        assert_eq!(display_name_from(""), "");
    }

    #[test]
    fn a_userinfo_failure_does_not_look_like_a_dead_session() {
        // Only a rejected *grant* should open the login prompt; failing to look
        // up a display name must not.
        let err = anyhow!("userinfo request failed 401 Unauthorized: Unauthorized");
        assert!(!is_auth_required_error(&err.to_string()));
    }

    #[test]
    fn logged_in_identity_falls_back_to_email_prefix_and_unknown_role() {
        let payload = serde_json::json!({
            "email": "ada@example.com",
        });
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let token = format!("header.{payload}.signature");

        let identity = logged_in_identity(&token).unwrap();
        assert_eq!(identity.name, "ada");
        assert_eq!(identity.user_id, "Unknown");
        assert_eq!(identity.role, "Unknown");
    }

    #[test]
    fn logged_in_identity_uses_user_id_when_no_name_claim_is_present() {
        let payload = serde_json::json!({
            "sub": "user-abc123",
            "role": "editor",
        });
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let token = format!("header.{payload}.signature");

        let identity = logged_in_identity(&token).unwrap();
        assert_eq!(identity.name, "user-abc123");
        assert_eq!(identity.user_id, "user-abc123");
        assert_eq!(identity.role, "editor");
    }

    #[test]
    fn only_a_rejected_grant_forces_a_new_login() {
        // A dead or revoked refresh token: the stored credential is useless.
        assert!(is_permanent_grant_failure(403, Some("invalid_grant")));
        assert!(is_permanent_grant_failure(401, Some("invalid_grant")));
        assert!(is_permanent_grant_failure(400, Some("invalid_client")));
        // A rejection we don't have a code for is still a rejection.
        assert!(is_permanent_grant_failure(401, None));

        // Transient: retrying later works, so don't make the user log in again.
        assert!(!is_permanent_grant_failure(429, Some("too_many_requests")));
        assert!(!is_permanent_grant_failure(500, None));
        assert!(!is_permanent_grant_failure(503, None));
        // Even a 429 that somehow carries a grant error is still a rate limit.
        assert!(!is_permanent_grant_failure(429, Some("invalid_grant")));
        // A malformed request isn't fixed by logging in.
        assert!(!is_permanent_grant_failure(400, Some("invalid_request")));
    }

    #[test]
    fn only_permanent_failures_get_the_prefix_that_opens_the_login_prompt() {
        let permanent = token_endpoint_error(
            "token refresh",
            403,
            r#"{"error":"invalid_grant","error_description":"Unknown or invalid refresh token."}"#,
        );
        assert!(is_auth_required_error(&permanent.to_string()));
        assert!(permanent.to_string().contains("Unknown or invalid refresh"));

        let transient = token_endpoint_error("token refresh", 429, "Too Many Requests");
        assert!(
            !is_auth_required_error(&transient.to_string()),
            "a rate limit must not prompt for login: {transient}"
        );

        let outage = token_endpoint_error("token refresh", 503, "");
        assert!(!is_auth_required_error(&outage.to_string()));
    }

    fn shared(access_token: &str, refresh_token: &str, expires_at: Option<u64>) -> SharedTokens {
        shared_saving_to(None, access_token, refresh_token, expires_at)
    }

    fn shared_saving_to(
        path: Option<PathBuf>,
        access_token: &str,
        refresh_token: &str,
        expires_at: Option<u64>,
    ) -> SharedTokens {
        let config = crate::config::Config {
            auth_access_token: access_token.into(),
            auth_refresh_token: refresh_token.into(),
            auth_expires_at: expires_at,
            ..Default::default()
        };
        shared_tokens(&config, path)
    }

    fn tokens(access_token: &str, refresh_token: &str) -> AuthTokens {
        AuthTokens {
            access_token: access_token.into(),
            refresh_token: refresh_token.into(),
            expires_at: in_an_hour(),
        }
    }

    fn in_an_hour() -> Option<u64> {
        Some(now_unix_seconds() + 3600)
    }

    fn rejected() -> anyhow::Error {
        api_error("test API", reqwest::StatusCode::UNAUTHORIZED, "no")
    }

    fn saved_refresh_token(path: &std::path::Path) -> String {
        let config: crate::config::Config =
            toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(config.auth_issuer, ISSUER);
        config.auth_refresh_token
    }

    #[test]
    fn tokens_from_another_issuer_or_none_count_as_signed_out() {
        for issuer in ["", "https://polyhavenadmin.eu.auth0.com"] {
            let mut config = crate::config::Config {
                auth_issuer: issuer.into(),
                auth_access_token: "access".into(),
                auth_refresh_token: "refresh".into(),
                auth_expires_at: in_an_hour(),
                ..Default::default()
            };
            forget_foreign_tokens(&mut config);
            assert!(!config.has_access_token() && !config.can_refresh_access_token());
            assert_eq!(config.auth_expires_at, None);
        }
    }

    #[test]
    fn tokens_from_our_issuer_survive_a_restart() {
        let mut config = crate::config::Config::default();
        apply_tokens(&mut config, &tokens("access", "refresh"));
        forget_foreign_tokens(&mut config);
        assert!(config.has_access_token() && config.can_refresh_access_token());
    }

    #[test]
    fn a_401_is_refreshed_and_retried_once_with_the_new_login_already_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let state = shared_saving_to(Some(path.clone()), "old", "refresh-1", in_an_hour());
        let seen = Mutex::new(Vec::new());

        let answer = state.call(
            |spent| {
                assert_eq!(spent, "refresh-1");
                Ok(tokens("new", "refresh-2"))
            },
            |token| {
                seen.lock().unwrap().push(token.to_string());
                if token == "old" {
                    return Err(rejected());
                }
                assert_eq!(saved_refresh_token(&path), "refresh-2");
                Ok("assets")
            },
        );

        assert_eq!(answer.unwrap(), "assets");
        assert_eq!(*seen.lock().unwrap(), ["old", "new"]);
    }

    #[test]
    fn a_second_401_asks_for_a_login_instead_of_trying_again() {
        let state = shared("old", "refresh-1", in_an_hour());
        let (refreshes, calls) = (AtomicUsize::new(0), AtomicUsize::new(0));

        let err = state
            .call(
                |_| {
                    refreshes.fetch_add(1, Ordering::SeqCst);
                    Ok(tokens("new", "refresh-2"))
                },
                |_| -> Result<()> {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(rejected())
                },
            )
            .unwrap_err();

        assert!(is_auth_required_error(&err.to_string()), "{err}");
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_401_that_cannot_be_refreshed_asks_for_a_login_only_when_the_grant_is_dead() {
        let failing = |status, body: &'static str| {
            shared("old", "refresh-1", in_an_hour())
                .call(
                    |_| Err(token_endpoint_error("token refresh", status, body)),
                    |_| -> Result<()> { Err(rejected()) },
                )
                .unwrap_err()
                .to_string()
        };
        assert!(is_auth_required_error(&failing(400, r#"{"error":"invalid_grant"}"#)));
        assert!(!is_auth_required_error(&failing(503, "")));
    }

    #[test]
    fn only_a_401_is_retried() {
        let state = shared("good", "refresh-1", in_an_hour());
        for status in [403, 404, 500] {
            let err = state
                .call(
                    |_| panic!("must not refresh"),
                    |_| -> Result<()> {
                        let status = reqwest::StatusCode::from_u16(status).unwrap();
                        Err(api_error("test API", status, "no"))
                    },
                )
                .unwrap_err();
            assert!(!is_auth_required_error(&err.to_string()));
        }
    }

    #[test]
    fn requests_rejected_together_share_one_refresh() {
        let state = shared("old", "refresh-1", in_an_hour());
        let refreshes = AtomicUsize::new(0);
        let all_rejected = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    state
                        .call(
                            |_| {
                                refreshes.fetch_add(1, Ordering::SeqCst);
                                std::thread::sleep(Duration::from_millis(50));
                                Ok(tokens("new", "refresh-2"))
                            },
                            |token| {
                                if token == "old" {
                                    all_rejected.wait();
                                    return Err(rejected());
                                }
                                Ok(())
                            },
                        )
                        .unwrap();
                });
            }
        });
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_login_finished_during_a_refresh_is_not_overwritten_by_it() {
        let state = shared("expired", "refresh-1", Some(0));
        let token = state
            .access_token(None, &|_: &str| {
                state.set(&tokens("from-login", "login-refresh"));
                Ok(tokens("from-refresh", "refresh-2"))
            })
            .unwrap();
        assert_eq!(token, "from-login");
        assert_eq!(state.read().refresh_token, "login-refresh");
    }

    #[test]
    fn a_config_holding_spent_credentials_is_brought_up_to_date() {
        let state = shared("old", "refresh-1", Some(0));
        let mut config = crate::config::Config::default();
        assert!(state.copy_to(&mut config));
        assert!(!state.copy_to(&mut config), "nothing new");

        state
            .access_token(None, &|_: &str| Ok(tokens("new", "refresh-2")))
            .unwrap();
        assert!(state.copy_to(&mut config));
        assert_eq!(config.auth_refresh_token, "refresh-2");
    }

    #[test]
    fn a_valid_shared_token_is_reused_without_a_refresh() {
        // Comfortably beyond the early-expiry buffer.
        let tokens = shared("still-good", "refresh", in_an_hour());

        let token = tokens
            .access_token(None, &|_: &str| {
                panic!("an unexpired token must not trigger a refresh")
            })
            .unwrap();

        assert_eq!(token, "still-good");
    }

    #[test]
    fn without_a_refresh_token_the_user_is_asked_to_log_in() {
        let tokens = shared("", "", None);

        let err = with_access_token(&tokens, |_| Ok(())).unwrap_err();

        assert!(is_auth_required_error(&err.to_string()));
    }

    /// The UI thread persists credentials while workers are running, so its
    /// update must never be blocked by an in-flight refresh.
    #[test]
    fn storing_tokens_does_not_wait_on_a_refresh_in_flight() {
        let tokens = shared("expired", "refresh", Some(0));
        let held = tokens.refreshing.lock().unwrap();

        let updated = AuthTokens {
            access_token: "from-login".into(),
            refresh_token: "new-refresh".into(),
            expires_at: Some(now_unix_seconds() + 3600),
        };
        tokens.set(&updated);
        assert_eq!(tokens.read().access_token, "from-login");
        assert_eq!(
            with_access_token(&tokens, |token| Ok(token.to_string())).unwrap(),
            "from-login",
            "the freshly stored token should be used without refreshing"
        );

        drop(held);
    }

    #[test]
    fn tokens_are_treated_as_expired_early_so_requests_cannot_race_the_clock() {
        // Expires in 30s — inside the buffer, so refresh before using it.
        assert!(access_token_expired(Some(1_030), 1_000));
        assert!(!access_token_expired(Some(1_120), 1_000));
        // No recorded expiry means we can't trust it.
        assert!(access_token_expired(None, 1_000));
    }
}
