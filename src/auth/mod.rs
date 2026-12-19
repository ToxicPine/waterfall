//! Account authentication, native ChatGPT OAuth (browser PKCE + device code),
//! Codex fallback credential resolution, and secret redaction.
use crate::environment::InvalidSetting;
use std::{
    fmt, fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    response::Html,
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url, header, redirect::Policy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::TcpListener,
    process::{ChildStdin, ChildStdout},
    sync::{Mutex as AsyncMutex, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{options::executable, process::isolate_process_group};

mod profiles;
use profiles::TokenSlot;
pub use profiles::{AccountEdit, Accounts, Profile};

pub const ENV_ACCESS_TOKEN: &str = "WATERFALL_ACCESS_TOKEN";
pub const ENV_ACCOUNT_ID: &str = "WATERFALL_ACCOUNT_ID";

pub const OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const OAUTH_ISSUER: &str = "https://auth.openai.com";
pub const OAUTH_ORIGINATOR: &str = "waterfall";
pub const OAUTH_LOOPBACK_HOST: &str = "127.0.0.1";
pub const OAUTH_LOOPBACK_PORT: u16 = 1455;
pub const OAUTH_REDIRECT_PATH: &str = "/auth/callback";

const APP_SERVER_TIMEOUT: Duration = Duration::from_secs(5);
const STATUS_APP_SERVER_TIMEOUT: Duration = Duration::from_secs(2);
const BROWSER_LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEVICE_APPROVAL_WINDOW_SECS: u64 = 15 * 60;
const REFRESH_MARGIN_SECS: u64 = 120;
const CLIENT_VERSION: &str = "26.1217.1002610";
// Preserve the Skydive wire identity used by the streaming endpoint.
const USER_AGENT: &str = "Skydive/1.0 (macOS) SkydiveEvents/1";

static REFRESH_LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();

fn refresh_lock() -> &'static AsyncMutex<()> {
    REFRESH_LOCK.get_or_init(|| AsyncMutex::new(()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthSource {
    Env,
    LocalAuth(PathBuf),
    AuthFile(PathBuf),
    CodexAppServer,
}

impl fmt::Display for AuthSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env => write!(f, "env ({ENV_ACCESS_TOKEN})"),
            Self::LocalAuth(path) => write!(f, "Waterfall sign-in ({})", path.display()),
            Self::AuthFile(path) => write!(f, "auth.json ({})", path.display()),
            Self::CodexAppServer => write!(f, "codex app-server"),
        }
    }
}

/// Non-secret summary of the active account for UI display and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSummary {
    pub source: AuthSource,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub account_id: Option<String>,
    pub can_sign_out: bool,
    pub needs_refresh: bool,
    pub expired: bool,
}

impl AccountSummary {
    pub fn display_label(&self) -> String {
        let plan_label = self
            .plan
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|plan| format!("ChatGPT {}", capitalize_first(plan)));
        let email = self
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (plan_label, email) {
            (Some(plan), Some(email)) => format!("{plan} · {email}"),
            (Some(plan), None) => plan,
            (None, Some(email)) => email.to_owned(),
            (None, None) => match &self.source {
                AuthSource::Env => "Signed in via environment token".to_owned(),
                AuthSource::LocalAuth(_) => "ChatGPT account".to_owned(),
                AuthSource::AuthFile(_) => "Signed in via Codex".to_owned(),
                AuthSource::CodexAppServer => "Signed in via Codex app-server".to_owned(),
            },
        }
    }

    pub fn short_label(&self) -> String {
        if self.expired {
            return "Sign-in expired".to_owned();
        }
        if let Some(email) = self
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return truncate_chars(email, 26);
        }
        if let Some(plan) = self
            .plan
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!("ChatGPT {}", capitalize_first(plan));
        }
        match &self.source {
            AuthSource::Env => "Env token".to_owned(),
            AuthSource::LocalAuth(_) => "Signed in".to_owned(),
            AuthSource::AuthFile(_) | AuthSource::CodexAppServer => "Codex".to_owned(),
        }
    }

    pub fn source_label(&self) -> &'static str {
        match &self.source {
            AuthSource::Env => ENV_ACCESS_TOKEN,
            AuthSource::LocalAuth(_) => "Waterfall sign-in",
            AuthSource::AuthFile(_) => "Codex auth.json",
            AuthSource::CodexAppServer => "Codex app-server",
        }
    }

    pub fn source_detail(&self) -> String {
        match &self.source {
            AuthSource::Env => format!("Environment variable ({ENV_ACCESS_TOKEN})"),
            AuthSource::LocalAuth(path) => {
                format!("Waterfall ({})", crate::config::display_path(path))
            }
            AuthSource::AuthFile(path) => {
                format!("Codex ({})", crate::config::display_path(path))
            }
            AuthSource::CodexAppServer => "Codex app-server".to_owned(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AuthStatus {
    #[default]
    Unknown,
    SignedOut {
        reason: Option<String>,
    },
    SignedIn(AccountSummary),
}

impl AuthStatus {
    pub fn is_signed_in(&self) -> bool {
        matches!(self, Self::SignedIn(_))
    }

    pub fn is_signed_out(&self) -> bool {
        matches!(self, Self::SignedOut { .. })
    }

    pub fn summary(&self) -> Option<&AccountSummary> {
        match self {
            Self::SignedIn(summary) => Some(summary),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInMethod {
    /// Browser PKCE with loopback callback, automatically falling back to device code
    /// if the callback port or browser is unavailable.
    Auto,
    /// Browser PKCE with loopback callback only.
    Browser,
    /// One-time device-code approval flow (works even without a local loopback callback).
    DeviceCode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignInProgress {
    Starting,
    BrowserPending {
        auth_url: String,
    },
    DeviceCode {
        user_code: String,
        verification_url: String,
        browser_opened: bool,
    },
    Exchanging,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    headers: Arc<header::HeaderMap>,
    access_token: String,
    account_id: Option<String>,
    source: AuthSource,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field("has_account_id", &self.account_id.is_some())
            .field("source", &self.source)
            .finish()
    }
}

#[derive(Debug)]
enum CredentialError {
    Token,
    Account,
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Token => "Missing or invalid access token",
            Self::Account => "Invalid account ID",
        })
    }
}
impl std::error::Error for CredentialError {}

impl Credentials {
    pub(crate) fn from_environment(
        token: &str,
        account: Option<&str>,
    ) -> Result<Self, InvalidSetting> {
        let account = account
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        Self::new(token.trim(), account, AuthSource::Env).map_err(|problem| InvalidSetting {
            key: match problem {
                CredentialError::Token => ENV_ACCESS_TOKEN,
                CredentialError::Account => ENV_ACCOUNT_ID,
            },
            reason: "is empty or contains invalid header characters",
        })
    }

    // Parse once at the credential boundary. Building additional HTTP clients
    // for the same account only clones the validated, sensitive headers.
    fn new(
        access_token: impl Into<String>,
        account_id: Option<String>,
        source: AuthSource,
    ) -> Result<Self, CredentialError> {
        let access_token = access_token.into();
        let token = access_token.trim();
        if token.is_empty() {
            return Err(CredentialError::Token);
        }
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| CredentialError::Token)?;
        auth.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, auth);
        if let Some(id) = account_id.as_deref().filter(|id| !id.is_empty()) {
            let mut value =
                header::HeaderValue::from_str(id).map_err(|_| CredentialError::Account)?;
            value.set_sensitive(true);
            headers.insert("chatgpt-account-id", value);
        }
        headers.insert(
            "oai-client-version",
            header::HeaderValue::from_static(CLIENT_VERSION),
        );
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        Ok(Self {
            access_token,
            account_id,
            source,
            headers: Arc::new(headers),
        })
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    /// Partition local state by both workspace and member. Opaque credentials
    /// can authenticate a session but cannot identify a stable history owner.
    pub(crate) fn task_scope(&self) -> Option<String> {
        task_scope(self.account_id()?, self.access_token())
    }

    pub fn source(&self) -> &AuthSource {
        &self.source
    }

    /// Replace any occurrence of the bearer access token with `<redacted>`.
    pub fn redact(&self, text: &str) -> String {
        redact_secrets(text, &[self.access_token.as_str()])
    }

    /// Build a strict HTTPS-only, non-redirecting HTTP client with credential headers.
    pub fn client(&self) -> Result<Client> {
        Client::builder()
            .https_only(true)
            .default_headers((*self.headers).clone())
            .user_agent(USER_AGENT)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| anyhow!("{}", self.redact(&e.to_string())))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredTokens {
    #[serde(default)]
    id_token: String,
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
    #[serde(default)]
    expires_at: u64,
}

impl fmt::Debug for StoredTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredTokens")
            .field("id_token", &"<redacted>")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("plan", &self.plan)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl StoredTokens {
    fn remove_task_history(&self, path: &Path) {
        let Some(dir) = path.parent() else { return };
        let account = self
            .account_id
            .clone()
            .or_else(|| extract_jwt_claims(&self.id_token, &self.access_token).account_id);
        if let Some(scope) = account.and_then(|id| task_scope(&id, &self.access_token))
            && let Err(e) = crate::tasks::clear(dir, &scope)
        {
            crate::failure::report("removing signed-out task history", None, &e);
        }
    }
    fn summary(&self, source: AuthSource, now_secs: u64, can_sign_out: bool) -> AccountSummary {
        let has_refresh = !self.refresh_token.trim().is_empty();
        let is_past_exp = self.expires_at > 0 && now_secs >= self.expires_at;
        let is_expiring =
            self.expires_at > 0 && now_secs.saturating_add(REFRESH_MARGIN_SECS) >= self.expires_at;
        AccountSummary {
            source,
            email: self.email.clone(),
            plan: self.plan.clone(),
            account_id: self.account_id.clone(),
            can_sign_out,
            needs_refresh: is_expiring && has_refresh,
            expired: is_past_exp && !has_refresh,
        }
    }

    fn needs_refresh_at(&self, now_secs: u64) -> bool {
        self.expires_at > 0 && now_secs.saturating_add(REFRESH_MARGIN_SECS) >= self.expires_at
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct JwtClaims {
    account_id: Option<String>,
    email: Option<String>,
    plan: Option<String>,
    expires_at: Option<u64>,
}

fn task_scope(account: &str, token: &str) -> Option<String> {
    let claims = decode_jwt_payload(token)?;
    let subject = claims.get("sub")?.as_str()?.trim();
    if account.is_empty() || subject.is_empty() {
        return None;
    }
    Some(format!("{}:{account}{subject}", account.len()))
}

fn decode_jwt_payload(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    let unpadded = payload.trim_end_matches('=');
    let bytes = URL_SAFE_NO_PAD.decode(unpadded).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn extract_jwt_claims(id_token: &str, access_token: &str) -> JwtClaims {
    fn nested_obj<'a>(
        claims: Option<&'a Value>,
        key: &str,
    ) -> Option<&'a serde_json::Map<String, Value>> {
        claims?.get(key)?.as_object()
    }

    let id = decode_jwt_payload(id_token);
    let access = decode_jwt_payload(access_token);

    let auth_id = nested_obj(id.as_ref(), "https://api.openai.com/auth");
    let auth_access = nested_obj(access.as_ref(), "https://api.openai.com/auth");
    let profile_id = nested_obj(id.as_ref(), "https://api.openai.com/profile");
    let profile_access = nested_obj(access.as_ref(), "https://api.openai.com/profile");

    let account_id = first_non_empty_str(&[
        auth_id
            .and_then(|o| o.get("chatgpt_account_id"))
            .and_then(Value::as_str),
        auth_access
            .and_then(|o| o.get("chatgpt_account_id"))
            .and_then(Value::as_str),
    ]);
    let email = first_non_empty_str(&[
        id.as_ref()
            .and_then(|c| c.get("email"))
            .and_then(Value::as_str),
        profile_id
            .and_then(|o| o.get("email"))
            .and_then(Value::as_str),
        access
            .as_ref()
            .and_then(|c| c.get("email"))
            .and_then(Value::as_str),
        profile_access
            .and_then(|o| o.get("email"))
            .and_then(Value::as_str),
    ]);
    let plan = first_non_empty_str(&[
        auth_id
            .and_then(|o| o.get("chatgpt_plan_type"))
            .and_then(Value::as_str),
        auth_access
            .and_then(|o| o.get("chatgpt_plan_type"))
            .and_then(Value::as_str),
    ]);
    let expires_at = access
        .as_ref()
        .and_then(|c| c.get("exp"))
        .and_then(Value::as_u64);

    JwtClaims {
        account_id,
        email,
        plan,
        expires_at,
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        let token = secret.trim();
        if !token.is_empty() {
            out = out.replace(token, "<redacted>");
        }
    }
    out
}

fn capitalize_first(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

/// Waterfall's own tokens are separate from credentials managed by Codex.
pub fn local_auth_path() -> Option<PathBuf> {
    crate::config::default_state_dir().map(|dir| dir.join("auth.json"))
}

fn auth_directory(path: &Path) -> Result<&Path> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);

    use std::os::unix::fs::DirBuilderExt;
    builder.mode(0o700);
    builder
        .create(parent)
        .with_context(|| format!("Creating auth directory {}", parent.display()))?;
    Ok(parent)
}

fn save_private_json(path: &Path, tokens: &impl Serialize) -> Result<()> {
    let parent = auth_directory(path)?;
    let serialized = serde_json::to_string_pretty(tokens).context("Serializing auth tokens")?;
    let tmp = parent.join(format!(".auth.{}.tmp", Uuid::new_v4().simple()));
    let write_result = (|| -> Result<()> {
        let mut open = fs::OpenOptions::new();
        open.create_new(true).write(true);

        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
        let mut file = open
            .open(&tmp)
            .with_context(|| format!("Creating temporary auth file in {}", parent.display()))?;
        file.write_all(serialized.as_bytes())
            .with_context(|| format!("Writing {}", path.display()))?;
        file.write_all(b"\n")
            .with_context(|| format!("Writing {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("Syncing {}", path.display()))?;
        drop(file);
        fs::rename(&tmp, path).with_context(|| format!("Replacing {}", path.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

#[cfg(test)]
fn save_stored_tokens(path: &Path, tokens: &StoredTokens) -> Result<()> {
    TokenSlot {
        path,
        profile: None,
    }
    .save_login(tokens, false)
}

#[cfg(test)]
fn load_stored_tokens(path: &Path) -> Result<StoredTokens> {
    TokenSlot {
        path,
        profile: None,
    }
    .load()?
    .context("Missing default tokens")
}

fn normalize_tokens(mut stored: StoredTokens) -> Result<StoredTokens> {
    stored.access_token = stored.access_token.trim().to_owned();
    stored.id_token = stored.id_token.trim().to_owned();
    stored.refresh_token = stored.refresh_token.trim().to_owned();
    ensure!(
        !stored.access_token.is_empty(),
        "Incomplete Waterfall auth file"
    );
    let claims = extract_jwt_claims(&stored.id_token, &stored.access_token);
    if stored
        .account_id
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        stored.account_id = claims.account_id;
    }
    if stored.email.as_deref().is_none_or(|s| s.trim().is_empty()) {
        stored.email = claims.email;
    }
    if stored.plan.as_deref().is_none_or(|s| s.trim().is_empty()) {
        stored.plan = claims.plan;
    }
    if stored.expires_at == 0
        && let Some(exp) = claims.expires_at
    {
        stored.expires_at = exp;
    }
    Ok(stored)
}

fn clear_stored_tokens_at(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("Removing {}", path.display())),
    }
}

/// Remove Waterfall's own stored OAuth tokens without modifying Codex CLI credentials.
pub(crate) fn sign_out_for(accounts: &Accounts) -> Result<bool> {
    let Some(path) = local_auth_path() else {
        return Ok(false);
    };
    TokenSlot {
        path: &path,
        profile: accounts.current.as_ref(),
    }
    .sign_out()
}

#[derive(Clone, Debug)]
struct OAuthConfig {
    issuer: String,
    allow_http: bool,
    browser_timeout: Duration,
    device_window_secs: u64,
    poll_override: Option<Duration>,
}

impl Default for OAuthConfig {
    fn default() -> Self {
        Self {
            issuer: OAUTH_ISSUER.to_owned(),
            allow_http: false,
            browser_timeout: BROWSER_LOGIN_TIMEOUT,
            device_window_secs: DEVICE_APPROVAL_WINDOW_SECS,
            poll_override: None,
        }
    }
}

impl OAuthConfig {
    fn http_client(&self) -> Result<Client> {
        Client::builder()
            .https_only(!self.allow_http)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(20))
            .user_agent(format!("waterfall/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .context("Creating OAuth HTTP client")
    }
}

#[derive(Deserialize)]
struct AuthFile {
    tokens: AuthTokens,
}

#[derive(Deserialize)]
struct AuthTokens {
    #[serde(default)]
    id_token: Option<String>,
    access_token: String,
    account_id: String,
}

struct ResolveEnv {
    profile: Option<Profile>,
    environment: Option<Credentials>,
    local_auth_path: Option<PathBuf>,
    codex_home: Option<PathBuf>,
    home: Option<PathBuf>,
    codex_bin: Option<PathBuf>,
    app_server_timeout: Duration,
    oauth: OAuthConfig,
    now_secs: Option<u64>,
}

impl ResolveEnv {
    fn for_accounts(accounts: &Accounts) -> Self {
        let startup = crate::environment::get();
        let use_default = accounts.current.is_none();
        let use_environment = use_default
            && accounts
                .bound
                .as_ref()
                .is_none_or(|id| id.source == AuthSource::Env);
        Self {
            profile: accounts.current.clone(),
            environment: startup.credentials.clone().filter(|_| use_environment),
            local_auth_path: local_auth_path(),
            codex_home: startup.codex_home.clone(),
            home: startup.home.clone(),
            codex_bin: use_default.then(|| executable("codex")).flatten(),
            app_server_timeout: APP_SERVER_TIMEOUT,
            oauth: OAuthConfig::default(),
            now_secs: None,
        }
    }

    fn now(&self) -> u64 {
        self.now_secs.unwrap_or_else(unix_now_secs)
    }
}

fn auth_json_path(codex_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    codex_home
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("auth.json"))
        .or_else(|| {
            home.filter(|p| !p.as_os_str().is_empty())
                .map(|h| h.join(".codex").join("auth.json"))
        })
}

fn parse_auth_json(contents: &str, path: &Path, source: AuthSource) -> Result<Credentials> {
    let (creds, _) = parse_auth_json_with_summary(contents, path, source, unix_now_secs())?;
    Ok(creds)
}

fn parse_auth_json_with_summary(
    contents: &str,
    path: &Path,
    source: AuthSource,
    now_secs: u64,
) -> Result<(Credentials, AccountSummary)> {
    let AuthFile { tokens } = serde_json::from_str(contents).with_context(|| {
        format!(
            "Missing or invalid ChatGPT login in Codex auth.json ({})",
            path.display()
        )
    })?;
    let access_token = tokens.access_token.trim();
    let account_id = tokens.account_id.trim();
    ensure!(
        !access_token.is_empty() && !account_id.is_empty(),
        "Incomplete Codex account in {}",
        path.display()
    );
    let claims = extract_jwt_claims(tokens.id_token.as_deref().unwrap_or(""), access_token);
    let expired = claims
        .expires_at
        .is_some_and(|exp| exp > 0 && now_secs >= exp);
    let summary = AccountSummary {
        source: source.clone(),
        email: claims.email,
        plan: claims.plan,
        account_id: Some(account_id.to_owned()),
        can_sign_out: false,
        needs_refresh: false,
        expired,
    };
    let creds = Credentials::new(access_token.to_owned(), Some(account_id.to_owned()), source)?;
    Ok((creds, summary))
}

/// Explicit credential loss. Network, rate-limit and entitlement errors stay retryable.
#[derive(Debug)]
pub(crate) struct SignInRequired;
impl fmt::Display for SignInRequired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sign in with ChatGPT again")
    }
}
impl std::error::Error for SignInRequired {}

#[derive(Clone, PartialEq, Eq)]
struct Identity {
    source: AuthSource,
    account_id: Option<String>,
}
impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Identity(..)")
    }
}

impl Accounts {
    pub(crate) fn bind(&mut self, summary: &AccountSummary) {
        self.bound = Some(Identity {
            source: summary.source.clone(),
            account_id: summary.account_id.clone(),
        });
    }

    pub(crate) fn matches_identity(&self, summary: &AccountSummary) -> bool {
        self.bound.as_ref().is_some_and(|expected| {
            summary.source == expected.source && summary.account_id == expected.account_id
        })
    }

    pub(crate) async fn check_access(&self) -> Result<()> {
        if self.bound.is_none() {
            return Ok(());
        }
        let status = inspect_status_for(self).await;
        ensure!(
            status
                .summary()
                .is_some_and(|s| !s.expired && self.matches_identity(s)),
            SignInRequired
        );
        Ok(())
    }
}

/// Named profiles only use their own native OAuth credentials.
/// The Default profile uses the original credential order.
/// 1. `WATERFALL_ACCESS_TOKEN` (with optional `WATERFALL_ACCOUNT_ID`)
/// 2. Waterfall's own stored OAuth tokens (`$XDG_STATE_HOME/waterfall/auth.json`), refreshing automatically when needed
/// 3. `$CODEX_HOME/auth.json` or `~/.codex/auth.json`
/// 4. `codex app-server --stdio` JSON-RPC (`initialize` -> `account/read`) fallback
pub(crate) async fn resolve_for(accounts: &Accounts) -> Result<Credentials> {
    let env = ResolveEnv::for_accounts(accounts);
    let creds = match resolve_with(&env).await {
        Ok(creds) => creds,
        Err(error) if accounts.bound.is_some() && accounts.check_access().await.is_err() => {
            return Err(error.context(SignInRequired));
        }
        Err(error) => return Err(error),
    };
    if let Some(expected) = &accounts.bound {
        let claims = extract_jwt_claims("", creds.access_token());
        let account_id = creds.account_id().or(claims.account_id.as_deref());
        ensure!(
            creds.source() == &expected.source
                && account_id == expected.account_id.as_deref()
                && !claims
                    .expires_at
                    .is_some_and(|exp| exp > 0 && env.now() >= exp),
            SignInRequired
        );
    }
    Ok(creds)
}

/// Inspect current authentication status without triggering network token refresh.
/// Suitable for displaying account status in Settings.
pub(crate) async fn inspect_status_for(accounts: &Accounts) -> AuthStatus {
    let mut env = ResolveEnv::for_accounts(accounts);
    env.app_server_timeout = STATUS_APP_SERVER_TIMEOUT;
    inspect_status_with(&env).await
}

async fn resolve_with(env: &ResolveEnv) -> Result<Credentials> {
    if env.profile.is_none()
        && let Some(credentials) = &env.environment
    {
        return Ok(credentials.clone());
    }

    if let Some(path) = &env.local_auth_path {
        let slot = TokenSlot {
            path,
            profile: env.profile.as_ref(),
        };
        if let Some(mut stored) = slot.load()? {
            if stored.needs_refresh_at(env.now()) {
                let _guard = refresh_lock().lock().await;
                stored = slot.load()?.context(SignInRequired)?;
                if stored.needs_refresh_at(env.now()) {
                    ensure!(!stored.refresh_token.is_empty(), SignInRequired);
                    let refreshed = refresh_tokens(&env.oauth, &stored)
                        .await
                        .context("Could not refresh the saved ChatGPT sign-in")?;
                    slot.save_refresh(&stored, &refreshed)?;
                    stored = refreshed;
                }
            }
            return Ok(Credentials::new(
                stored.access_token,
                stored.account_id,
                AuthSource::LocalAuth(path.clone()),
            )?);
        }
    }
    if let Some(p) = &env.profile {
        bail!(
            "Account '{}' is signed out. Sign in to this profile in Settings → Account.",
            p.name
        );
    }

    let primary_path = auth_json_path(env.codex_home.as_deref(), env.home.as_deref());
    let file_err = match &primary_path {
        Some(path) => match fs::read_to_string(path) {
            Ok(contents) => {
                return parse_auth_json(&contents, path, AuthSource::AuthFile(path.clone()));
            }
            Err(err) => format!("{}: {err}", path.display()),
        },
        None => "HOME and CODEX_HOME are unset".to_owned(),
    };

    if let Some(codex) = &env.codex_bin {
        match resolve_via_app_server(codex, primary_path.as_deref(), env.app_server_timeout).await {
            Ok(creds) => return Ok(creds),
            Err(app_err) => {
                bail!(
                    "Cannot load credentials ({file_err}; codex app-server fallback failed: {app_err:#}). Click Sign in, run `waterfall --login` or `codex login`, or set {ENV_ACCESS_TOKEN}."
                );
            }
        }
    }

    bail!(
        "Cannot open Codex auth.json ({file_err}) and `codex` was not found on PATH. Click Sign in, run `waterfall --login` or `codex login`, or set {ENV_ACCESS_TOKEN}."
    )
}

async fn inspect_status_with(env: &ResolveEnv) -> AuthStatus {
    let now = env.now();

    if env.profile.is_none()
        && let Some(credentials) = &env.environment
    {
        let claims = extract_jwt_claims("", credentials.access_token());
        let account_id = credentials.account_id.clone().or(claims.account_id);
        let expired = claims.expires_at.is_some_and(|exp| exp > 0 && now >= exp);
        return AuthStatus::SignedIn(AccountSummary {
            source: AuthSource::Env,
            email: claims.email,
            plan: claims.plan,
            account_id,
            can_sign_out: false,
            needs_refresh: false,
            expired,
        });
    }

    if let Some(path) = &env.local_auth_path {
        let slot = TokenSlot {
            path,
            profile: env.profile.as_ref(),
        };
        match slot.load() {
            Ok(Some(stored)) => {
                return AuthStatus::SignedIn(stored.summary(
                    AuthSource::LocalAuth(path.clone()),
                    now,
                    true,
                ));
            }
            Ok(None) => (),
            Err(err) => {
                return AuthStatus::SignedOut {
                    reason: Some(err.to_string()),
                };
            }
        }
    }
    if env.profile.is_some() {
        return AuthStatus::SignedOut { reason: None };
    }

    let primary_path = auth_json_path(env.codex_home.as_deref(), env.home.as_deref());
    if let Some(path) = &primary_path
        && let Ok(contents) = fs::read_to_string(path)
        && let Ok((_, summary)) =
            parse_auth_json_with_summary(&contents, path, AuthSource::AuthFile(path.clone()), now)
    {
        return AuthStatus::SignedIn(summary);
    }

    if let Some(codex) = &env.codex_bin
        && let Ok(creds) =
            resolve_via_app_server(codex, primary_path.as_deref(), env.app_server_timeout).await
    {
        let claims = extract_jwt_claims("", creds.access_token());
        let expired = claims.expires_at.is_some_and(|exp| exp > 0 && now >= exp);
        return AuthStatus::SignedIn(AccountSummary {
            source: creds.source().clone(),
            email: claims.email,
            plan: claims.plan,
            account_id: creds.account_id().map(str::to_owned).or(claims.account_id),
            can_sign_out: false,
            needs_refresh: false,
            expired,
        });
    }

    AuthStatus::SignedOut { reason: None }
}

struct Pkce {
    verifier: String,
    challenge: String,
}

impl Pkce {
    fn generate() -> Self {
        let mut bytes = [0u8; 64];
        for chunk in bytes.as_chunks_mut::<16>().0 {
            chunk.copy_from_slice(Uuid::new_v4().as_bytes());
        }
        let verifier = URL_SAFE_NO_PAD.encode(bytes);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
        }
    }
}

fn random_state() -> String {
    let mut bytes = [0u8; 32];
    for chunk in bytes.as_chunks_mut::<16>().0 {
        chunk.copy_from_slice(Uuid::new_v4().as_bytes());
    }
    URL_SAFE_NO_PAD.encode(bytes)
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(
                char::from_digit(u32::from(byte >> 4), 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
            out.push(
                char::from_digit(u32::from(byte & 0x0f), 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
        }
    }
    out
}

fn encode_form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn auth_error_message(status: reqwest::StatusCode, body: &str, secrets: &[&str]) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let raw_msg = parsed
        .as_ref()
        .and_then(|v| {
            first_non_empty_str(&[
                v.get("error_description").and_then(Value::as_str),
                v.get("detail").and_then(Value::as_str),
                v.pointer("/error/message").and_then(Value::as_str),
                v.get("error").and_then(Value::as_str),
            ])
        })
        .unwrap_or_else(|| body.trim().to_owned());
    let collapsed = raw_msg.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = redact_secrets(&collapsed, secrets);
    let snippet = truncate_chars(&redacted, 200);
    if snippet.is_empty() {
        format!("ChatGPT sign-in failed (HTTP {})", status.as_u16())
    } else {
        format!("ChatGPT sign-in failed ({}): {snippet}", status.as_u16())
    }
}

fn parse_oauth_tokens(
    response: &Value,
    previous: Option<&StoredTokens>,
    now_secs: u64,
) -> Result<StoredTokens> {
    let id_token = response
        .get("id_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| previous.map(|p| p.id_token.clone()))
        .unwrap_or_default();
    let access_token = response
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| previous.map(|p| p.access_token.clone()))
        .context("The account returned no usable access token")?;
    let refresh_token = response
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| previous.map(|p| p.refresh_token.clone()))
        .unwrap_or_default();

    let claims = extract_jwt_claims(&id_token, &access_token);
    let expires_in_exp = response
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|&secs| secs > 0)
        .map(|secs| now_secs.saturating_add(secs));
    let expires_at = claims.expires_at.or(expires_in_exp).unwrap_or(0);

    Ok(StoredTokens {
        id_token,
        access_token,
        refresh_token,
        account_id: claims
            .account_id
            .or_else(|| previous.and_then(|p| p.account_id.clone())),
        email: claims
            .email
            .or_else(|| previous.and_then(|p| p.email.clone())),
        plan: claims
            .plan
            .or_else(|| previous.and_then(|p| p.plan.clone())),
        expires_at,
    })
}

async fn exchange_authorization_code(
    config: &OAuthConfig,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<StoredTokens> {
    let http = config.http_client()?;
    let secrets = [code, code_verifier];
    let body = encode_form(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", OAUTH_CLIENT_ID),
        ("code_verifier", code_verifier),
    ]);
    let response = http
        .post(format!("{}/oauth/token", config.issuer))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            anyhow!(
                "Exchanging sign-in code: {}",
                redact_secrets(&e.to_string(), &secrets)
            )
        })?;
    let status = response.status();
    let text = response.text().await.map_err(|e| {
        anyhow!(
            "Reading token response: {}",
            redact_secrets(&e.to_string(), &secrets)
        )
    })?;
    if !status.is_success() {
        bail!("{}", auth_error_message(status, &text, &secrets));
    }
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| anyhow!("The account returned an unreadable sign-in response"))?;
    parse_oauth_tokens(&parsed, None, unix_now_secs())
}

fn refresh_rejected(status: StatusCode, body: &str) -> bool {
    if status == StatusCode::UNAUTHORIZED {
        return true;
    }
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    matches!(
        value["error"]
            .as_str()
            .or_else(|| value["error"]["code"].as_str()),
        Some(
            "invalid_grant"
                | "invalid_token"
                | "refresh_token_reused"
                | "refresh_token_expired"
                | "refresh_token_revoked"
        )
    )
}

async fn refresh_tokens(config: &OAuthConfig, previous: &StoredTokens) -> Result<StoredTokens> {
    ensure!(
        !previous.refresh_token.trim().is_empty(),
        "No refresh token available"
    );
    let http = config.http_client()?;
    let secrets = [
        previous.refresh_token.as_str(),
        previous.access_token.as_str(),
        previous.id_token.as_str(),
    ];
    let payload = json!({
        "client_id": OAUTH_CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": previous.refresh_token,
    });
    let response = http
        .post(format!("{}/oauth/token", config.issuer))
        .json(&payload)
        .send()
        .await
        .map_err(|e| {
            anyhow!(
                "Refreshing ChatGPT token: {}",
                redact_secrets(&e.to_string(), &secrets)
            )
        })?;
    let status = response.status();
    let text = response.text().await.map_err(|e| {
        anyhow!(
            "Reading refresh response: {}",
            redact_secrets(&e.to_string(), &secrets)
        )
    })?;
    if !status.is_success() {
        let error = anyhow!("{}", auth_error_message(status, &text, &secrets));
        return Err(if refresh_rejected(status, &text) {
            error.context(SignInRequired)
        } else {
            error
        });
    }
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| anyhow!("The account returned an unreadable refresh response"))?;
    parse_oauth_tokens(&parsed, Some(previous), unix_now_secs())
}

#[derive(Clone)]
struct CallbackState {
    expected_state: String,
    tx: Arc<Mutex<Option<oneshot::Sender<Result<String>>>>>,
    shutdown: CancellationToken,
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

fn callback_html(title: &str, body: &str, ok: bool) -> Html<String> {
    let accent = if ok { "#0e7eeb" } else { "#d92d2d" };
    let title = html_escape(title);
    let body = html_escape(body);
    Html(format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} — Waterfall</title>
<style>
  body {{ font-family: system-ui, -apple-system, Segoe UI, sans-serif; background: #f8fafd; color: #141f32; display: flex; align-items: center; justify-content: center; min-height: 100vh; margin: 0; padding: 24px; }}
  .card {{ background: #fff; border: 1px solid #cbd6e5; border-radius: 14px; padding: 28px 32px; max-width: 420px; box-shadow: 0 8px 28px rgba(20, 31, 50, 0.08); text-align: center; }}
  .dot {{ width: 12px; height: 12px; border-radius: 999px; background: {accent}; display: inline-block; margin-bottom: 12px; }}
  h1 {{ font-size: 19px; margin: 0 0 8px; }}
  p {{ font-size: 14px; color: #586882; margin: 0; line-height: 1.5; }}
</style>
</head>
<body>
  <div class="card">
    <div class="dot"></div>
    <h1>{title}</h1>
    <p>{body}</p>
  </div>
</body>
</html>"#
    ))
}

async fn oauth_callback_handler(
    State(state): State<CallbackState>,
    Query(query): Query<CallbackQuery>,
) -> (StatusCode, Html<String>) {
    if let Some(err) = query
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let detail = query
            .error_description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(err);
        if let Some(tx) = state.tx.lock().unwrap().take() {
            let _ = tx.send(Err(anyhow!("ChatGPT sign-in was declined: {detail}")));
        }
        state.shutdown.cancel();
        return (
            StatusCode::BAD_REQUEST,
            callback_html("Sign-in canceled", detail, false),
        );
    }

    if query.state.as_deref() != Some(state.expected_state.as_str()) {
        if let Some(tx) = state.tx.lock().unwrap().take() {
            let _ = tx.send(Err(anyhow!("OAuth state mismatch in sign-in callback")));
        }
        state.shutdown.cancel();
        return (
            StatusCode::BAD_REQUEST,
            callback_html(
                "Sign-in failed",
                "The sign-in state did not match. Return to Waterfall and try again.",
                false,
            ),
        );
    }

    let Some(code) = query
        .code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        if let Some(tx) = state.tx.lock().unwrap().take() {
            let _ = tx.send(Err(anyhow!(
                "Sign-in callback did not include an authorization code"
            )));
        }
        state.shutdown.cancel();
        return (
            StatusCode::BAD_REQUEST,
            callback_html(
                "Sign-in failed",
                "Missing authorization code. Return to Waterfall and try again.",
                false,
            ),
        );
    };

    if let Some(tx) = state.tx.lock().unwrap().take() {
        let _ = tx.send(Ok(code.to_owned()));
    }
    state.shutdown.cancel();
    (
        StatusCode::OK,
        callback_html(
            "Signed in to Waterfall",
            "You can close this tab and return to Waterfall.",
            true,
        ),
    )
}

fn build_authorize_url(
    issuer: &str,
    redirect_uri: &str,
    pkce: &Pkce,
    state: &str,
) -> Result<String> {
    let mut url = Url::parse(&format!("{issuer}/oauth/authorize"))
        .context("Building OAuth authorization URL")?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", OAUTH_CLIENT_ID)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", OAUTH_ORIGINATOR)
        .append_pair("state", state);
    Ok(url.into())
}

async fn sign_in_browser_with_listener<F>(
    config: &OAuthConfig,
    listener: TcpListener,
    method: SignInMethod,
    open_browser: bool,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<StoredTokens>
where
    F: FnMut(SignInProgress),
{
    let port = listener
        .local_addr()
        .context("Reading local OAuth callback port")?
        .port();
    let redirect_uri = format!("http://localhost:{port}{OAUTH_REDIRECT_PATH}");
    let pkce = Pkce::generate();
    let expected_state = random_state();
    let auth_url = build_authorize_url(&config.issuer, &redirect_uri, &pkce, &expected_state)?;

    // The bound listener can already queue a redirect. Do not leave a
    // callback server running if the desktop has no browser handler.
    if open_browser && let Err(error) = open_browser_url(&auth_url) {
        if method == SignInMethod::Browser {
            return Err(error);
        }
        drop(listener);
        tracing::warn!("Could not launch sign-in browser, switching to a device code");
        return sign_in_device_code_with(config, false, cancel, on_progress).await;
    }

    let (code_tx, code_rx) = oneshot::channel::<Result<String>>();
    let server_shutdown = CancellationToken::new();
    let callback_state = CallbackState {
        expected_state,
        tx: Arc::new(Mutex::new(Some(code_tx))),
        shutdown: server_shutdown.clone(),
    };

    let app = Router::new()
        .route(OAUTH_REDIRECT_PATH, get(oauth_callback_handler))
        .with_state(callback_state);

    // Also stop accepting callbacks if the caller drops the sign-in future.
    let _shutdown = server_shutdown.clone().drop_guard();
    let shutdown_signal = server_shutdown.clone();
    let mut server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal.cancelled_owned())
            .await
            .context("Serving the local sign-in callback")
    });

    on_progress(SignInProgress::BrowserPending { auth_url });

    let code_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(anyhow!("Sign-in canceled")),
        res = timeout(config.browser_timeout, code_rx) => match res {
            Ok(Ok(inner)) => inner,
            Ok(Err(_)) => Err(anyhow!("Sign-in callback listener closed unexpectedly")),
            Err(_) => Err(anyhow!("Sign-in timed out before the browser returned")),
        },
    };

    server_shutdown.cancel();
    let stopped = match timeout(Duration::from_secs(2), &mut server).await {
        Ok(join) => join
            .context("Joining the sign-in callback server")
            .and_then(|v| v),
        Err(error) => {
            server.abort();
            Err(error).context("Timed out stopping the sign-in callback server")
        }
    };
    let code = crate::failure::with_cleanup(code_result, stopped, "Closing the sign-in callback")?;
    if cancel.is_cancelled() {
        bail!("Sign-in canceled");
    }

    on_progress(SignInProgress::Exchanging);
    let tokens = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Sign-in canceled"),
        res = exchange_authorization_code(config, &code, &redirect_uri, &pkce.verifier) => res?,
    };
    Ok(tokens)
}

#[derive(Clone, Debug)]
struct DeviceCodeChallenge {
    user_code: String,
    verification_url: String,
    device_auth_id: String,
    poll_interval: Duration,
}

async fn request_device_code(config: &OAuthConfig) -> Result<DeviceCodeChallenge> {
    let http = config.http_client()?;
    let response = http
        .post(format!(
            "{}/api/accounts/deviceauth/usercode",
            config.issuer
        ))
        .json(&json!({ "client_id": OAUTH_CLIENT_ID }))
        .send()
        .await
        .context("Contacting ChatGPT sign-in service")?;
    let status = response.status();
    let text = response
        .text()
        .await
        .context("Reading ChatGPT device-code response")?;
    if !status.is_success() {
        if status == reqwest::StatusCode::NOT_FOUND {
            bail!("This account cannot sign in by device code");
        }
        bail!("{}", auth_error_message(status, &text, &[]));
    }
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| anyhow!("The account returned an unreadable sign-in response"))?;
    let user_code = parsed
        .get("user_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("The account returned no sign-in code")?
        .to_owned();
    let device_auth_id = parsed
        .get("device_auth_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("The account returned no device authorization ID")?
        .to_owned();
    let raw_interval = parsed
        .get("interval")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .unwrap_or(5)
        .clamp(1, 60);
    let poll_interval = config
        .poll_override
        .unwrap_or_else(|| Duration::from_secs(raw_interval));
    Ok(DeviceCodeChallenge {
        user_code,
        verification_url: format!("{}/codex/device", config.issuer),
        device_auth_id,
        poll_interval,
    })
}

async fn sign_in_device_code_with<F>(
    config: &OAuthConfig,
    open_browser: bool,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<StoredTokens>
where
    F: FnMut(SignInProgress),
{
    on_progress(SignInProgress::Starting);
    let challenge = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Sign-in canceled"),
        res = request_device_code(config) => res?,
    };

    let browser_opened = open_browser
        && open_browser_url(&challenge.verification_url)
            .inspect_err(|_| tracing::warn!("Could not open device approval page"))
            .is_ok();
    on_progress(SignInProgress::DeviceCode {
        user_code: challenge.user_code.clone(),
        verification_url: challenge.verification_url,
        browser_opened,
    });

    let http = config.http_client()?;
    let poll_secs = challenge.poll_interval.as_secs().max(1);
    let attempts = (config.device_window_secs / poll_secs).max(1);
    let payload = json!({
        "device_auth_id": challenge.device_auth_id,
        "user_code": challenge.user_code,
    });
    let mut reached = false;
    let mut last_network_err: Option<String> = None;

    for _ in 0..attempts {
        if cancel.is_cancelled() {
            bail!("Sign-in canceled");
        }
        let poll = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Sign-in canceled"),
            res = http
                .post(format!("{}/api/accounts/deviceauth/token", config.issuer))
                .json(&payload)
                .send() => res,
        };
        match poll {
            Ok(response) => {
                reached = true;
                let status = response.status();
                let text = response
                    .text()
                    .await
                    .map_err(reqwest::Error::without_url)
                    .context("Reading device-code approval")?;
                if status == reqwest::StatusCode::FORBIDDEN
                    || status == reqwest::StatusCode::NOT_FOUND
                {
                    // Approval still pending.
                } else if !status.is_success() {
                    bail!("{}", auth_error_message(status, &text, &[]));
                } else {
                    let granted: Value = serde_json::from_str(&text)
                        .map_err(|_| anyhow!("Unreadable device-code approval response"))?;
                    let auth_code = granted
                        .get("authorization_code")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .context("Missing authorization_code in approval response")?;
                    let code_verifier = granted
                        .get("code_verifier")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .context("Missing code_verifier in approval response")?;
                    on_progress(SignInProgress::Exchanging);
                    let redirect_uri = format!("{}/deviceauth/callback", config.issuer);
                    let tokens = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => bail!("Sign-in canceled"),
                        res = exchange_authorization_code(
                            config,
                            auth_code,
                            &redirect_uri,
                            code_verifier,
                        ) => res?,
                    };
                    return Ok(tokens);
                }
            }
            Err(err) => {
                last_network_err = Some(err.to_string());
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Sign-in canceled"),
            _ = tokio::time::sleep(challenge.poll_interval) => {}
        }
    }

    if !reached && let Some(err) = last_network_err {
        bail!("Could not reach ChatGPT sign-in service: {err}");
    }
    bail!("That sign-in code expired before it was approved")
}

async fn sign_in_with<F>(
    config: &OAuthConfig,
    (path, accounts): (&Path, &Accounts),
    method: SignInMethod,
    bind_port: u16,
    open_browser: bool,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<AccountSummary>
where
    F: FnMut(SignInProgress),
{
    let completion = cancel.clone();
    let tokens = match method {
        SignInMethod::DeviceCode => {
            sign_in_device_code_with(config, open_browser, cancel, on_progress).await
        }
        SignInMethod::Browser | SignInMethod::Auto => {
            on_progress(SignInProgress::Starting);
            match TcpListener::bind((OAUTH_LOOPBACK_HOST, bind_port)).await {
                Ok(listener) => sign_in_browser_with_listener(
                    config, listener, method, open_browser, cancel, on_progress,
                ).await,
                Err(error) if method == SignInMethod::Browser => Err(error).with_context(|| {
                    format!("Could not open local sign-in callback on {OAUTH_LOOPBACK_HOST}:{bind_port}. Try device-code sign-in instead")
                }),
                Err(error) => {
                    tracing::warn!(kind = ?error.kind(), "Local callback unavailable, switching to a device code");
                    sign_in_device_code_with(config, open_browser, cancel, on_progress).await
                }
            }
        }
    }?;
    ensure!(!completion.is_cancelled(), "Sign-in canceled");
    let profile = accounts.current.as_ref();
    let create = profile.is_some_and(|p| !accounts.profiles.contains(p));
    TokenSlot { path, profile }.save_login(&tokens, create)?;
    Ok(tokens.summary(
        AuthSource::LocalAuth(path.to_path_buf()),
        unix_now_secs(),
        true,
    ))
}

/// Perform interactive native ChatGPT OAuth sign-in and store credentials in
/// Waterfall's user-scoped auth file (mode `0600` on Unix).
pub async fn sign_in<F>(
    method: SignInMethod,
    cancel: CancellationToken,
    on_progress: F,
) -> Result<AccountSummary>
where
    F: FnMut(SignInProgress),
{
    sign_in_for(&Accounts::load(None, false)?, method, cancel, on_progress).await
}

pub(crate) async fn sign_in_for(
    accounts: &Accounts,
    method: SignInMethod,
    cancel: CancellationToken,
    on_progress: impl FnMut(SignInProgress),
) -> Result<AccountSummary> {
    let save_path = local_auth_path()
        .context("Could not determine user state directory for storing sign-in credentials")?;
    sign_in_with(
        &OAuthConfig::default(),
        (&save_path, accounts),
        method,
        OAUTH_LOOPBACK_PORT,
        method != SignInMethod::DeviceCode,
        cancel,
        on_progress,
    )
    .await
}

fn validate_browser_url(url: &str) -> Result<()> {
    ensure!(
        url.starts_with("https://") && !url.chars().any(char::is_control),
        "Refusing to open non-HTTPS sign-in URL"
    );
    Ok(())
}

/// Open an HTTPS sign-in URL in the user's default desktop browser.
pub fn open_browser_url(url: &str) -> Result<()> {
    validate_browser_url(url)?;

    gtk::gio::AppInfo::launch_default_for_uri(url, None::<&gtk::gio::AppLaunchContext>)
        .context("Opening the default browser for sign-in")
}

async fn send_rpc(stdin: &mut ChildStdin, payload: &Value) -> Result<()> {
    stdin
        .write_all(format!("{payload}\n").as_bytes())
        .await
        .context("Writing JSON-RPC request to codex app-server")?;
    stdin
        .flush()
        .await
        .context("Flushing JSON-RPC request to codex app-server")
}

async fn read_rpc_response(
    lines: &mut Lines<BufReader<ChildStdout>>,
    expected_id: u64,
) -> Result<Value> {
    while let Some(line) = lines
        .next_line()
        .await
        .context("Reading JSON-RPC response from codex app-server")?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if message.get("id").and_then(Value::as_u64) != Some(expected_id) {
            continue;
        }
        if let Some(err) = message.get("error").filter(|v| !v.is_null()) {
            let detail = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown JSON-RPC error");
            bail!("codex app-server error: {detail}");
        }
        return message
            .get("result")
            .cloned()
            .context("codex app-server response missing result");
    }
    bail!("codex app-server closed stdout before responding")
}

fn first_non_empty_str(candidates: &[Option<&str>]) -> Option<String> {
    candidates
        .iter()
        .flatten()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_app_server_credentials(
    result: &Value,
    server_codex_home: Option<&Path>,
    primary_path: Option<&Path>,
) -> Result<Credentials> {
    let access_token = first_non_empty_str(&[
        result
            .pointer("/tokens/access_token")
            .and_then(Value::as_str),
        result
            .pointer("/tokens/accessToken")
            .and_then(Value::as_str),
        result.get("accessToken").and_then(Value::as_str),
        result.get("access_token").and_then(Value::as_str),
        result
            .pointer("/account/accessToken")
            .and_then(Value::as_str),
        result
            .pointer("/account/access_token")
            .and_then(Value::as_str),
    ]);
    let account_id = first_non_empty_str(&[
        result.pointer("/tokens/account_id").and_then(Value::as_str),
        result.pointer("/tokens/accountId").and_then(Value::as_str),
        result.get("accountId").and_then(Value::as_str),
        result.get("account_id").and_then(Value::as_str),
        result.get("chatgptAccountId").and_then(Value::as_str),
        result.pointer("/account/accountId").and_then(Value::as_str),
        result
            .pointer("/account/account_id")
            .and_then(Value::as_str),
        result
            .pointer("/account/chatgptAccountId")
            .and_then(Value::as_str),
        result
            .pointer("/workspaceRouting/chatgptAccountId")
            .and_then(Value::as_str),
    ]);
    if let Some(token) = access_token {
        return Ok(Credentials::new(
            token,
            account_id,
            AuthSource::CodexAppServer,
        )?);
    }

    if let Some(codex_home) = server_codex_home {
        let candidate = codex_home.join("auth.json");
        if (primary_path != Some(candidate.as_path()) || candidate.is_file())
            && let Ok(contents) = fs::read_to_string(&candidate)
        {
            return parse_auth_json(&contents, &candidate, AuthSource::CodexAppServer);
        }
    }

    match result.get("account") {
        None | Some(Value::Null) => bail!("no signed-in Codex account"),
        Some(account) => match account.get("type").and_then(Value::as_str) {
            Some("chatgpt") => bail!(
                "ChatGPT account is signed in via Codex, but no bearer token or auth.json was exposed"
            ),
            Some(kind) => bail!("Codex account type '{kind}' is not a ChatGPT login"),
            None => bail!("codex app-server did not return usable credentials"),
        },
    }
}

async fn app_server_exchange(
    stdin: &mut ChildStdin,
    lines: &mut Lines<BufReader<ChildStdout>>,
    primary_path: Option<&Path>,
) -> Result<Credentials> {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "waterfall",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    });
    send_rpc(stdin, &initialize).await?;
    let init_result = read_rpc_response(lines, 1).await?;
    let server_codex_home = init_result
        .get("codexHome")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let initialized = json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    });
    send_rpc(stdin, &initialized).await?;

    let account_read = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "account/read",
        "params": {
            "refreshToken": false
        }
    });
    send_rpc(stdin, &account_read).await?;
    let account_result = read_rpc_response(lines, 2).await?;
    extract_app_server_credentials(&account_result, server_codex_home.as_deref(), primary_path)
}

async fn resolve_via_app_server(
    codex: &Path,
    primary_path: Option<&Path>,
    limit: Duration,
) -> Result<Credentials> {
    let mut cmd = crate::process::command(codex);
    cmd.args(["app-server", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    isolate_process_group(&mut cmd);
    let mut attempts = 0u8;
    let mut child = loop {
        match cmd.spawn() {
            Ok(child) => break child,
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 5 => {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("Starting {}", codex.display()));
            }
        }
    };
    let mut stdin = child
        .stdin
        .take()
        .context("Missing codex app-server stdin")?;
    let stdout = child
        .stdout
        .take()
        .context("Missing codex app-server stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let outcome = timeout(
        limit,
        app_server_exchange(&mut stdin, &mut lines, primary_path),
    )
    .await;

    drop(stdin);
    drop(lines);
    let result = outcome
        .with_context(|| format!("timed out after {:.1}s", limit.as_secs_f64()))
        .and_then(|v| v);
    crate::failure::with_cleanup(
        result,
        child.kill().await.map_err(Into::into),
        "Stopping Codex app-server",
    )
}

/// Run interactive native ChatGPT OAuth sign-in from the CLI and verify credentials.
pub async fn login_for(accounts: &Accounts) -> Result<()> {
    println!("=== Waterfall Login ===");
    println!("Profile: {}", accounts.label());
    let cancel = CancellationToken::new();
    let cancel_signal = cancel.clone();
    let signal_task = tokio::spawn(async move {
        if crate::interrupt().await.is_ok() {
            cancel_signal.cancel();
        }
    });

    let summary = sign_in_for(
        accounts,
        SignInMethod::Auto,
        cancel,
        |progress| match progress {
            SignInProgress::Starting => {
                println!("Starting ChatGPT sign-in...");
            }
            SignInProgress::BrowserPending { auth_url } => {
                println!("Opened your browser to sign in with ChatGPT.");
                println!("If the browser did not open, visit:\n  {auth_url}");
                println!("Waiting for sign-in callback (Ctrl+C to cancel)...");
            }
            SignInProgress::DeviceCode {
                user_code,
                verification_url,
                ..
            } => {
                println!("Visit {verification_url} and enter this code:");
                println!("  {user_code}");
                println!("Waiting for approval (Ctrl+C to cancel)...");
            }
            SignInProgress::Exchanging => {
                println!("Completing sign-in...");
            }
        },
    )
    .await;

    signal_task.abort();
    let summary = summary?;

    println!("Verifying credentials...");
    let creds = resolve_for(accounts)
        .await
        .context("Sign-in succeeded, but Waterfall could not load credentials")?;
    println!("Login verified.");
    println!("  account     : {}", summary.display_label());
    println!("  auth source : {}", creds.source());
    if let Some(account_id) = creds.account_id() {
        println!("  account id  : {account_id}");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
