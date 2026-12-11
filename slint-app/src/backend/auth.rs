//! Authentik sign-in for the share service.
//!
//! Ported from `src-tauri/src/auth/`. The Slint app is a public OAuth2/OIDC
//! client: it runs the authorization code flow with PKCE (S256) in the system
//! browser and receives the code on the same loopback redirect the Tauri app
//! registered (`http://127.0.0.1:47823/callback`). Tokens are kept in
//! `~/.config/shmingus-clips/auth.json` (mode 0600), beside the existing
//! Tauri session, so both builds share one sign-in.
//!
//! The Slint app deliberately carries no HTTP or async runtime dependency yet
//! (see `slint-app/Cargo.toml`), so requests go through the `curl` binary and
//! the browser is opened with `xdg-open`. Both are already runtime
//! dependencies of the desktop app. Tokens are never logged and never leave
//! this module except as a bearer header.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::settings::config_dir;
use super::{BackendError, Result};

/// The Authentik application ("Clips").
pub const ISSUER: &str = "https://auth.shmingus.net/application/o/clips/";
pub const CLIENT_ID: &str = "3b3qlXdl8ZXav4OGMITMnApAzoU8hNNBeQqSqrCZ";
/// Registered with Authentik; the port is fixed and must not fall back to a
/// random one (Authentik matches redirect URIs strictly).
pub const REDIRECT_URI: &str = "http://127.0.0.1:47823/callback";
pub const CALLBACK_HOST: &str = "127.0.0.1";
pub const CALLBACK_PORT: u16 = 47823;
pub const CALLBACK_PATH: &str = "/callback";
/// `offline_access` is what earns a refresh token.
pub const SCOPES: &str = "openid profile email offline_access";

/// Waiting longer than this means the user gave up in the browser.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Used when the token endpoint does not state `expires_in`.
const DEFAULT_ACCESS_TTL_SECS: u64 = 3600;
/// Refresh this long before expiry instead of waiting for a 401 mid-upload.
const REFRESH_MARGIN_SECS: i64 = 60;
/// Small requests to Authentik and the discovery document.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const SIGN_IN_REQUIRED: &str = "Sign in with Authentik to continue.";
const SIGN_IN_AGAIN: &str = "Your Authentik session has expired. Sign in again.";

// ---------------------------------------------------------------------------
// Public sign-in state
// ---------------------------------------------------------------------------

/// What the account panel is allowed to see. Tokens are deliberately absent.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Account {
    pub signed_in: bool,
    pub name: Option<String>,
    pub email: Option<String>,
    pub sub: Option<String>,
    /// The Authentik profile picture URL, when the server sends one.
    pub picture: Option<String>,
}

impl Account {
    /// The name to show in the interface, when there is one.
    pub fn display_name(&self) -> Option<&str> {
        self.name
            .as_deref()
            .or(self.email.as_deref())
            .or(self.sub.as_deref())
    }
}

/// The persisted Authentik session.
///
/// Field names match the Tauri app's `auth.json` (`accessToken`, ...) so the
/// two frontends keep using one file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Unix seconds.
    pub expires_at: i64,
    pub sub: Option<String>,
    /// The Authentik username. Sessions written before this field existed only
    /// have `name`, which may be the person's real name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_username: Option<String>,
    pub name: Option<String>,
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct UserInfo {
    sub: String,
    name: Option<String>,
    preferred_username: Option<String>,
    email: Option<String>,
    picture: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OAuthError {
    error: String,
    error_description: Option<String>,
}

// ---------------------------------------------------------------------------
// Sign in / out
// ---------------------------------------------------------------------------

/// Only one loopback listener (and one browser window) may exist at a time.
static LOGIN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

struct LoginGuard;

impl LoginGuard {
    fn acquire() -> Result<Self> {
        if LOGIN_IN_PROGRESS
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(message("A sign-in is already in progress."));
        }
        Ok(Self)
    }
}

impl Drop for LoginGuard {
    fn drop(&mut self) {
        LOGIN_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

/// Sign in through the system browser and wait for Authentik's redirect.
///
/// Returns once the tokens are stored, so a successful return means
/// [`is_signed_in`] is true and [`account`] is available. The browser wait is
/// bounded by [`CALLBACK_TIMEOUT`].
pub fn sign_in() -> Result<()> {
    let _guard = LoginGuard::acquire()?;

    let discovery = discovery()?;
    let verifier = random_url_token()?;
    let challenge = pkce_challenge(&verifier);
    let state = random_url_token()?;
    let nonce = random_url_token()?;
    let url = authorize_url(&discovery, &challenge, &state, &nonce);

    // Bind before opening the browser so an occupied port fails loudly instead
    // of after the user has already approved the login.
    let listener = bind_callback()?;
    open_browser(&url)?;

    let code = wait_for_callback(&listener, &state, CALLBACK_TIMEOUT)?;
    let token = exchange_code(&discovery, &code, &verifier)?;
    let user = fetch_userinfo(&discovery, &token.access_token)?;

    let username = user.preferred_username.clone();
    let stored = StoredTokens {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at: now_secs().saturating_add(
            token
                .expires_in
                .unwrap_or(DEFAULT_ACCESS_TTL_SECS)
                .min(i64::MAX as u64) as i64,
        ),
        sub: Some(user.sub),
        preferred_username: username.clone(),
        // Older readers only know `name`, so keep that usable as well.
        name: username.or(user.name),
        email: user.email,
        picture: user.picture,
    };

    save_tokens(&stored).map_err(|err| {
        message(format!(
            "Signed in, but the tokens could not be stored on this computer: {err}"
        ))
    })?;
    Ok(())
}

/// Forget the stored sign-in. No server call is needed: the local tokens are
/// what uploads use.
pub fn sign_out() -> Result<()> {
    clear_tokens()
}

/// Whether this computer has a stored Authentik sign-in.
///
/// A stored but expired session still counts: the refresh token can usually
/// revive it, and [`access_token`] says so when it cannot.
pub fn is_signed_in() -> bool {
    load_tokens().is_some()
}

/// The public sign-in state, for the account panel. Never contains tokens.
pub fn account() -> Account {
    match load_tokens() {
        Some(tokens) => Account {
            signed_in: true,
            name: preferred_username(&tokens).or(tokens.name),
            email: tokens.email,
            sub: tokens.sub,
            picture: tokens.picture,
        },
        None => Account::default(),
    }
}

/// Re-read the profile from Authentik and store what it says.
///
/// Sessions saved before profile pictures were understood carry no `picture`,
/// and Authentik may change a name or avatar at any time. Signing in again is
/// not needed: the stored access token can ask for the userinfo once.
pub fn refresh_profile() -> Result<Account> {
    let token = access_token()?;
    let discovery = discovery()?;
    let user = fetch_userinfo(&discovery, &token)?;
    if let Some(mut tokens) = load_tokens() {
        tokens.preferred_username =
            user.preferred_username.or_else(|| tokens.preferred_username.take());
        tokens.name = user.name.or(tokens.name);
        tokens.email = user.email.or(tokens.email);
        tokens.picture = user.picture.or(tokens.picture);
        save_tokens(&tokens)?;
    }
    Ok(account())
}

/// The username to label the account with.
///
/// Sessions saved by this build carry `preferredUsername` directly; older
/// files only have the real name, but their access token still names the
/// user, so it is read from there before falling back to `name`.
fn preferred_username(tokens: &StoredTokens) -> Option<String> {
    tokens
        .preferred_username
        .clone()
        .or_else(|| preferred_username_from_token(&tokens.access_token))
}

fn preferred_username_from_token(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let claims: serde_json::Value = serde_json::from_slice(&base64_url_decode(payload)?).ok()?;
    claims
        .get("preferred_username")?
        .as_str()
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// Access tokens
// ---------------------------------------------------------------------------

/// A usable access token, refreshed first when it expires within a minute.
///
/// The error is actionable when the session is gone: the store has already
/// been cleared by then, so the next attempt starts from a clean sign-in.
pub fn access_token() -> Result<String> {
    let Some(tokens) = load_tokens() else {
        return Err(message(SIGN_IN_REQUIRED));
    };
    if !needs_refresh(now_secs(), tokens.expires_at) {
        return Ok(tokens.access_token);
    }

    // One refresh at a time: refresh tokens rotate, so two concurrent refreshes
    // with the same token would make the loser fail (and clear) the session.
    let _guard = refresh_lock()?;
    let Some(tokens) = load_tokens() else {
        return Err(message(SIGN_IN_REQUIRED));
    };
    if !needs_refresh(now_secs(), tokens.expires_at) {
        return Ok(tokens.access_token);
    }
    refresh_now(tokens).map(|tokens| tokens.access_token)
}

/// Force one refresh after the server rejected `stale`.
///
/// Callers pass the token that got a 401. If another request already refreshed
/// it in the meantime, the replacement is returned without a second refresh.
pub fn refreshed_access_token(stale: &str) -> Result<String> {
    let _guard = refresh_lock()?;
    let Some(tokens) = load_tokens() else {
        return Err(message(SIGN_IN_REQUIRED));
    };
    if tokens.access_token != stale && !needs_refresh(now_secs(), tokens.expires_at) {
        return Ok(tokens.access_token);
    }
    refresh_now(tokens).map(|tokens| tokens.access_token)
}

fn refresh_lock() -> Result<std::sync::MutexGuard<'static, ()>> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock()
        .map_err(|_| message("The Authentik session is in an unknown state. Restart the app."))
}

fn refresh_now(current: StoredTokens) -> Result<StoredTokens> {
    let Some(refresh_token) = current
        .refresh_token
        .clone()
        .filter(|token| !token.trim().is_empty())
    else {
        clear_stale();
        return Err(message(SIGN_IN_AGAIN));
    };

    let discovery = discovery()?;
    let response = http::post_form(
        &discovery.token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", CLIENT_ID),
        ],
        REQUEST_TIMEOUT,
    )?;

    if !(200..300).contains(&response.status) {
        if oauth_error(&response.body)
            .map(|error| error.error == "invalid_grant")
            .unwrap_or(false)
        {
            clear_stale();
            return Err(message(SIGN_IN_AGAIN));
        }
        return Err(token_failure(&response));
    }

    let next: TokenResponse = serde_json::from_str(&response.body).map_err(|err| {
        message(format!(
            "Authentik returned an unexpected token response: {err}"
        ))
    })?;
    if next.access_token.trim().is_empty() {
        return Err(message(
            "Authentik's token response did not include an access token.",
        ));
    }

    let stored = StoredTokens {
        access_token: next.access_token,
        // Authentik rotates refresh tokens: every refresh kills the old one.
        // Keeping the replacement is what makes the next refresh work.
        refresh_token: next.refresh_token.or(Some(refresh_token)),
        expires_at: now_secs().saturating_add(
            next.expires_in
                .unwrap_or(DEFAULT_ACCESS_TTL_SECS)
                .min(i64::MAX as u64) as i64,
        ),
        sub: current.sub,
        preferred_username: current.preferred_username,
        name: current.name,
        email: current.email,
        picture: current.picture,
    };

    // Persist before returning: if the rotated token is lost here, the server
    // will reject the old one on the next refresh.
    save_tokens(&stored).map_err(|err| {
        message(format!(
            "Could not save the refreshed Authentik session: {err}"
        ))
    })?;
    Ok(stored)
}

fn exchange_code(discovery: &Discovery, code: &str, verifier: &str) -> Result<TokenResponse> {
    let response = http::post_form(
        &discovery.token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", REDIRECT_URI),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier),
        ],
        REQUEST_TIMEOUT,
    )?;

    if !(200..300).contains(&response.status) {
        if oauth_error(&response.body)
            .map(|error| error.error == "invalid_grant")
            .unwrap_or(false)
        {
            return Err(message(
                "The sign-in code was not accepted (it may have expired). Try again.",
            ));
        }
        return Err(token_failure(&response));
    }

    let token: TokenResponse = serde_json::from_str(&response.body).map_err(|err| {
        message(format!(
            "Authentik returned an unexpected token response: {err}"
        ))
    })?;
    if token.access_token.trim().is_empty() {
        return Err(message(
            "Authentik's token response did not include an access token.",
        ));
    }
    Ok(token)
}

fn fetch_userinfo(discovery: &Discovery, access_token: &str) -> Result<UserInfo> {
    let response = http::get(
        &discovery.userinfo_endpoint,
        Some(access_token),
        REQUEST_TIMEOUT,
    )?;
    if !(200..300).contains(&response.status) {
        return Err(message(format!(
            "Authentik could not confirm the new sign-in (HTTP {}). Try again.",
            response.status
        )));
    }
    let user: UserInfo = serde_json::from_str(&response.body).map_err(|err| {
        message(format!(
            "Authentik described the account in an unexpected format: {err}"
        ))
    })?;
    if user.sub.trim().is_empty() {
        return Err(message(
            "Authentik did not say which account signed in. Try again.",
        ));
    }
    Ok(user)
}

/// Turn a non-2xx token response into an error. The body is not echoed: an
/// error page could still carry credentials.
fn token_failure(response: &http::HttpResponse) -> BackendError {
    match oauth_error(&response.body) {
        Some(error) => {
            let text = match error
                .error_description
                .filter(|description| !description.trim().is_empty())
            {
                Some(description) => format!(
                    "Authentik refused the sign-in ({}: {description}).",
                    error.error
                ),
                None => format!("Authentik refused the sign-in ({}).", error.error),
            };
            message(text)
        }
        None => message(format!(
            "Authentik refused the sign-in (HTTP {}).",
            response.status
        )),
    }
}

fn oauth_error(body: &str) -> Option<OAuthError> {
    serde_json::from_str(body).ok()
}

fn clear_stale() {
    let _ = clear_tokens();
}

// ---------------------------------------------------------------------------
// Authentik discovery
// ---------------------------------------------------------------------------

static DISCOVERY: OnceLock<Mutex<Option<Discovery>>> = OnceLock::new();

fn discovery() -> Result<Discovery> {
    let cache = DISCOVERY.get_or_init(|| Mutex::new(None));
    let mut cached = cache
        .lock()
        .map_err(|_| message("The Authentik sign-in configuration is in an unknown state."))?;
    if let Some(discovery) = cached.as_ref() {
        return Ok(discovery.clone());
    }
    let discovery = fetch_discovery()?;
    *cached = Some(discovery.clone());
    Ok(discovery)
}

/// `<issuer>/.well-known/openid-configuration`, without a doubled slash when
/// the issuer already ends in one.
fn discovery_url(issuer: &str) -> String {
    format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    )
}

fn fetch_discovery() -> Result<Discovery> {
    let url = discovery_url(ISSUER);
    let response = http::get(&url, None, Duration::from_secs(15))?;
    if !(200..300).contains(&response.status) {
        return Err(message(format!(
            "Authentik's sign-in configuration could not be read (HTTP {} at {url}).",
            response.status
        )));
    }
    let discovery: Discovery = serde_json::from_str(&response.body).map_err(|err| {
        message(format!(
            "Authentik's sign-in configuration was not valid JSON: {err}"
        ))
    })?;
    validate_discovery(&discovery, ISSUER)?;
    Ok(discovery)
}

/// The document must describe the issuer we asked about and use https
/// endpoints; anything else could send the code or tokens somewhere unintended.
fn validate_discovery(discovery: &Discovery, expected_issuer: &str) -> Result<()> {
    if discovery.issuer.trim_end_matches('/') != expected_issuer.trim_end_matches('/') {
        return Err(message(format!(
            "Authentik's discovery document belongs to {} instead of {expected_issuer}.",
            discovery.issuer
        )));
    }
    for (name, endpoint) in [
        ("authorization", &discovery.authorization_endpoint),
        ("token", &discovery.token_endpoint),
        ("userinfo", &discovery.userinfo_endpoint),
    ] {
        if !endpoint.starts_with("https://") || endpoint.len() <= "https://".len() {
            return Err(message(format!(
                "Authentik's {name} endpoint is not an https URL."
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// PKCE and the authorization request
// ---------------------------------------------------------------------------

/// PKCE verifier -> S256 challenge, both base64url without padding.
fn pkce_challenge(verifier: &str) -> String {
    base64_url(&sha256(verifier.as_bytes()))
}

/// 32 random bytes, base64url encoded: an unguessable `state` / `nonce`.
fn random_url_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    let mut file = std::fs::File::open("/dev/urandom").map_err(|err| {
        message(format!(
            "Could not read secure random data for the sign-in: {err}"
        ))
    })?;
    file.read_exact(&mut bytes).map_err(|err| {
        message(format!(
            "Could not read secure random data for the sign-in: {err}"
        ))
    })?;
    Ok(base64_url(&bytes))
}

fn authorize_url(discovery: &Discovery, challenge: &str, state: &str, nonce: &str) -> String {
    let params = [
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", REDIRECT_URI),
        ("scope", SCOPES),
        ("state", state),
        ("nonce", nonce),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ];
    let separator = if discovery.authorization_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    let query = params
        .iter()
        .map(|(key, value)| format!("{key}={}", urlencode(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{}{separator}{query}", discovery.authorization_endpoint)
}

// ---------------------------------------------------------------------------
// Loopback callback
// ---------------------------------------------------------------------------

const SUCCESS_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Signed in to Shmingus Clips</title>
<style>
  body { margin: 0; min-height: 100vh; display: grid; place-items: center;
         background: #14170f; color: #eef2e4;
         font: 16px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif; }
  main { max-width: 28rem; padding: 2rem; text-align: center; }
  h1 { font-size: 1.35rem; margin: 0 0 .5rem; }
  p { margin: 0; color: #b9c0a8; }
</style>
</head>
<body><main>
  <h1>Signed in to Shmingus Clips</h1>
  <p>You can close this window and return to the app.</p>
</main></body>
</html>
"#;

const FAILURE_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Shmingus Clips sign-in did not finish</title>
<style>
  body { margin: 0; min-height: 100vh; display: grid; place-items: center;
         background: #1a1410; color: #f4ece4;
         font: 16px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif; }
  main { max-width: 28rem; padding: 2rem; text-align: center; }
  h1 { font-size: 1.35rem; margin: 0 0 .5rem; }
  p { margin: 0; color: #c8b8aa; }
</style>
</head>
<body><main>
  <h1>Sign-in did not finish</h1>
  <p>You can close this window. Shmingus Clips will explain what happened.</p>
</main></body>
</html>
"#;

const NOT_FOUND_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Shmingus Clips</title></head>
<body><p>This address is only used to finish signing in to Shmingus Clips.</p></body>
</html>
"#;

fn bind_callback() -> Result<TcpListener> {
    TcpListener::bind((CALLBACK_HOST, CALLBACK_PORT)).map_err(|err| {
        message(format!(
            "Could not listen on {REDIRECT_URI} for the Authentik sign-in response: {err}. \
             Close any other copy of Shmingus Clips and try again."
        ))
    })
}

fn open_browser(url: &str) -> Result<()> {
    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| message(format!("Could not open your web browser to sign in: {err}")))
}

enum Parsed {
    /// Not the registered redirect path; answer 404 and keep waiting.
    Ignore,
    SignedIn(String),
    Failed(BackendError),
}

/// Wait for the redirect and return the authorization code.
fn wait_for_callback(
    listener: &TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    listener
        .set_nonblocking(true)
        .map_err(|err| message(format!("Could not listen for the sign-in response: {err}")))?;

    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let request = read_request(&mut stream).unwrap_or_default();
                match parse_callback(&request, expected_state) {
                    Parsed::Ignore => {
                        let _ = respond(&mut stream, "404 Not Found", NOT_FOUND_PAGE);
                    }
                    Parsed::SignedIn(code) => {
                        let _ = respond(&mut stream, "200 OK", SUCCESS_PAGE);
                        return Ok(code);
                    }
                    Parsed::Failed(error) => {
                        let _ = respond(&mut stream, "400 Bad Request", FAILURE_PAGE);
                        return Err(error);
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(message(
                        "Sign-in timed out after 5 minutes. Try again.",
                    ));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => {
                return Err(message(format!(
                    "Could not receive the Authentik sign-in response: {err}"
                )));
            }
        }
    }
}

/// Parse the HTTP request line and the authorization response parameters.
fn parse_callback(request: &str, expected_state: &str) -> Parsed {
    let Some(request_line) = request.lines().next() else {
        return Parsed::Ignore;
    };
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Parsed::Ignore;
    };
    let Some(target) = parts.next() else {
        return Parsed::Ignore;
    };
    if method != "GET" {
        return Parsed::Ignore;
    }

    let Some((path, query)) = split_target(target) else {
        return Parsed::Ignore;
    };
    if path != CALLBACK_PATH {
        return Parsed::Ignore;
    }

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut description = None;
    for (key, value) in parse_query(&query) {
        match key.as_str() {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "error" => error = Some(value),
            "error_description" => description = Some(value),
            _ => {}
        }
    }

    if let Some(error) = error {
        let text = if error == "access_denied" {
            "Sign-in was cancelled in the browser.".to_string()
        } else {
            match description.filter(|text| !text.trim().is_empty()) {
                Some(description) => {
                    format!("Authentik could not sign you in ({error}: {description}).")
                }
                None => format!("Authentik could not sign you in ({error})."),
            }
        };
        return Parsed::Failed(message(text));
    }

    match state {
        None => Parsed::Failed(message(
            "Authentik's sign-in response did not include a state; try again.",
        )),
        Some(state) if state != expected_state => Parsed::Failed(message(
            "The sign-in response did not match this request (state mismatch). Try again.",
        )),
        Some(_) => match code {
            Some(code) if !code.is_empty() => Parsed::SignedIn(code),
            _ => Parsed::Failed(message(
                "Authentik's sign-in response did not include a code; try again.",
            )),
        },
    }
}

/// Split a request target into a decoded path and its raw query.
fn split_target(target: &str) -> Option<(String, String)> {
    // The browser may send an absolute-form target through a proxy.
    let target = match target.find("://") {
        Some(index) => {
            let rest = &target[index + 3..];
            match rest.find('/') {
                Some(slash) => &rest[slash..],
                None => "/",
            }
        }
        None => target,
    };
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query.to_string()),
        None => (target, String::new()),
    };
    Some((percent_decode(path, false), query))
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((percent_decode(key, true), percent_decode(value, true)))
        })
        .collect()
}

/// Decode `%XX` escapes; with `plus_space`, `+` is a space (query rules).
fn percent_decode(value: &str, plus_space: bool) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = &value[index + 1..index + 3];
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            b'+' if plus_space => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() >= 16 * 1024 {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

// ---------------------------------------------------------------------------
// Token storage
// ---------------------------------------------------------------------------

fn default_path() -> PathBuf {
    config_dir().join("auth.json")
}

fn load_tokens() -> Option<StoredTokens> {
    let path = default_path();
    let raw = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_tokens(tokens: &StoredTokens) -> Result<()> {
    let path = default_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            message(format!(
                "Could not create {}: {err}",
                parent.display()
            ))
        })?;
    }

    let json = serde_json::to_vec_pretty(tokens)
        .map_err(|err| message(format!("Could not encode the Authentik session: {err}")))?;
    let temp = path.with_extension("json.tmp");

    let written = write_private(&temp, &json);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(message(format!(
            "Could not write the Authentik sign-in to {}: {err}",
            path.display()
        )));
    }
    if let Err(err) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(message(format!(
            "Could not store the Authentik sign-in at {}: {err}",
            path.display()
        )));
    }
    let _ = set_private(&path);
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        set_private(path)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

fn set_private(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn clear_tokens() -> Result<()> {
    match std::fs::remove_file(default_path()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(message(format!(
            "Could not clear the Authentik sign-in: {err}"
        ))),
    }
}

fn needs_refresh(now_secs: i64, expires_at: i64) -> bool {
    expires_at.saturating_sub(now_secs) <= REFRESH_MARGIN_SECS
}

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Minimal HTTP transport (curl)
// ---------------------------------------------------------------------------
//
// `slint-app/Cargo.toml` has no HTTP crate, and this task must not add one, so
// requests shell out to curl. The arguments are passed as an argv array: no
// shell is involved, so URLs and tokens are never re-parsed as commands.

pub(crate) mod http {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::{Result, message};

    #[derive(Debug)]
    pub struct HttpResponse {
        pub status: u16,
        pub body: String,
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempBody(PathBuf);

    impl Drop for TempBody {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn temp_body_path() -> PathBuf {
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "shmingus-clips-http-{}-{counter}.body",
            std::process::id()
        ))
    }

    fn run(timeout: Duration, extra: Vec<OsString>) -> Result<HttpResponse> {
        let body = TempBody(temp_body_path());
        let mut args: Vec<OsString> = vec![
            "-sS".into(),
            "--proto".into(),
            "=https,http".into(),
            "--connect-timeout".into(),
            "10".into(),
            "--max-time".into(),
            timeout.as_secs().max(1).to_string().into(),
            "--user-agent".into(),
            format!("Shmingus-Clips/{}", env!("CARGO_PKG_VERSION")).into(),
            "--output".into(),
            body.0.clone().into_os_string(),
            "--write-out".into(),
            "%{http_code}".into(),
        ];
        args.extend(extra);

        let output = Command::new("curl")
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| {
                message(format!(
                    "Could not start curl, which this build uses for network requests: {err}"
                ))
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(message(if detail.is_empty() {
                "The network request failed (curl exited unsuccessfully).".to_string()
            } else {
                format!("The network request failed: {detail}")
            }));
        }

        let status = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<u16>()
            .map_err(|err| message(format!("curl reported an unreadable status: {err}")))?;
        let raw = std::fs::read(&body.0).unwrap_or_default();
        Ok(HttpResponse {
            status,
            body: String::from_utf8_lossy(&raw).into_owned(),
        })
    }

    fn auth_header(token: Option<&str>) -> Vec<OsString> {
        match token {
            Some(token) => vec!["--header".into(), format!("Authorization: Bearer {token}").into()],
            None => Vec::new(),
        }
    }

    pub fn get(url: &str, bearer: Option<&str>, timeout: Duration) -> Result<HttpResponse> {
        let mut extra = auth_header(bearer);
        extra.push(url.into());
        run(timeout, extra)
    }

    pub fn post_form(
        url: &str,
        fields: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpResponse> {
        let mut extra: Vec<OsString> = vec!["--request".into(), "POST".into()];
        for (key, value) in fields {
            extra.push("--data-urlencode".into());
            extra.push(format!("{key}={value}").into());
        }
        extra.push(url.into());
        run(timeout, extra)
    }

    pub fn delete(
        url: &str,
        bearer: Option<&str>,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpResponse> {
        let mut extra: Vec<OsString> = vec!["--request".into(), "DELETE".into()];
        extra.extend(auth_header(bearer));
        for (name, value) in headers {
            extra.push("--header".into());
            extra.push(format!("{name}: {value}").into());
        }
        extra.push(url.into());
        run(timeout, extra)
    }

    /// `text_fields` are sent with `--form-string` (no `@` interpretation);
    /// `files` are `(field name, local path)` pairs sent with `--form`.
    pub fn multipart(
        url: &str,
        bearer: Option<&str>,
        text_fields: &[(&str, &str)],
        files: &[(&str, &Path)],
        timeout: Duration,
    ) -> Result<HttpResponse> {
        let mut extra: Vec<OsString> = Vec::new();
        extra.extend(auth_header(bearer));
        for (name, value) in text_fields {
            extra.push("--form-string".into());
            extra.push(format!("{name}={value}").into());
        }
        for (name, path) in files {
            extra.push("--form".into());
            extra.push(format!("{name}=@{}", path.display()).into());
        }
        extra.push(url.into());
        run(timeout, extra)
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn message(text: impl Into<String>) -> BackendError {
    BackendError::Message(text.into())
}

fn base64_url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (a << 16) | (b << 8) | c;
        out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

/// Decode base64url without padding, as used by a JWT payload.
fn base64_url_decode(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        Some(match byte {
            b'A'..=b'Z' => (byte - b'A') as u32,
            b'a'..=b'z' => (byte - b'a') as u32 + 26,
            b'0'..=b'9' => (byte - b'0') as u32 + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        })
    }

    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes() {
        // Padding is optional for JWTs and carries no data.
        if byte == b'=' {
            continue;
        }
        buffer = (buffer << 6) | value(byte)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// Percent-encode everything outside the RFC 3986 unreserved set.
pub(crate) fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// SHA-256 (FIPS 180-4), used only for the PKCE S256 challenge.
fn sha256(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut data = input.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in data.chunks(64) {
        let mut w = [0u32; 64];
        for (index, word) in chunk.chunks(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (index, word) in h.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovery() -> Discovery {
        Discovery {
            issuer: ISSUER.to_string(),
            authorization_endpoint: "https://auth.shmingus.net/application/o/authorize/"
                .to_string(),
            token_endpoint: "https://auth.shmingus.net/application/o/token/".to_string(),
            userinfo_endpoint: "https://auth.shmingus.net/application/o/userinfo/".to_string(),
        }
    }

    #[test]
    fn sha256_matches_the_fips_vectors() {
        assert_eq!(
            base64_url(&sha256(b"")),
            "47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU"
        );
        assert_eq!(
            base64_url(&sha256(b"abc")),
            "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"
        );
    }

    #[test]
    fn pkce_matches_the_rfc_7636_s256_example() {
        let challenge = pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn base64url_has_no_padding_and_uses_the_url_alphabet() {
        assert_eq!(base64_url(b"\x00"), "AA");
        assert_eq!(base64_url(b"\xff\xff"), "__8");
        assert_eq!(base64_url(b"a"), "YQ");
    }

    #[test]
    fn the_authorize_url_carries_every_parameter_the_flow_needs() {
        let url = authorize_url(&discovery(), "challenge-1", "state-1", "nonce-1");
        assert!(url.starts_with("https://auth.shmingus.net/application/o/authorize/?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains(&format!("client_id={CLIENT_ID}")));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A47823%2Fcallback"));
        assert!(url.contains("scope=openid%20profile%20email%20offline_access"));
        assert!(url.contains("state=state-1"));
        assert!(url.contains("nonce=nonce-1"));
        assert!(url.contains("code_challenge=challenge-1"));
        assert!(url.contains("code_challenge_method=S256"));
        // A public client proves itself with PKCE, never a secret.
        assert!(!url.contains("client_secret"));
    }

    #[test]
    fn the_discovery_url_is_built_from_the_issuer_without_doubling_the_slash() {
        assert_eq!(
            discovery_url(ISSUER),
            "https://auth.shmingus.net/application/o/clips/.well-known/openid-configuration"
        );
        assert_eq!(
            discovery_url("https://example.com/"),
            "https://example.com/.well-known/openid-configuration"
        );
    }

    #[test]
    fn a_document_for_another_issuer_is_refused() {
        let mut document = discovery();
        document.issuer = "https://evil.example/".into();
        assert!(validate_discovery(&document, ISSUER).is_err());
        document.issuer = "https://auth.shmingus.net/application/o/clips".into();
        validate_discovery(&document, ISSUER).expect("same issuer without slash");
    }

    #[test]
    fn an_endpoint_that_is_not_https_is_refused() {
        let mut document = discovery();
        document.token_endpoint = "http://auth.shmingus.net/token".into();
        assert!(validate_discovery(&document, ISSUER).is_err());
    }

    #[test]
    fn a_matching_callback_yields_the_code() {
        match parse_callback(
            "GET /callback?code=the-code&state=expected HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "expected",
        ) {
            Parsed::SignedIn(code) => assert_eq!(code, "the-code"),
            _ => panic!("expected a code"),
        }
    }

    #[test]
    fn a_callback_with_percent_encoded_values_is_decoded() {
        match parse_callback(
            "GET /callback?code=a%2Fb&state=state%201 HTTP/1.1\r\n\r\n",
            "state 1",
        ) {
            Parsed::SignedIn(code) => assert_eq!(code, "a/b"),
            _ => panic!("expected a code"),
        }
    }

    #[test]
    fn a_state_from_another_login_is_refused() {
        match parse_callback(
            "GET /callback?code=the-code&state=other HTTP/1.1\r\n\r\n",
            "expected",
        ) {
            Parsed::Failed(error) => {
                assert!(error.to_string().contains("did not match"), "{error}")
            }
            _ => panic!("expected a failure"),
        }
    }

    #[test]
    fn an_error_response_is_reported_with_its_description() {
        match parse_callback(
            "GET /callback?error=access_denied&error_description=User+cancelled&state=expected HTTP/1.1\r\n\r\n",
            "expected",
        ) {
            Parsed::Failed(error) => {
                assert!(error.to_string().contains("cancelled"), "{error}")
            }
            _ => panic!("expected a failure"),
        }
    }

    #[test]
    fn other_paths_and_requests_are_ignored() {
        for request in [
            "GET /favicon.ico HTTP/1.1\r\n\r\n",
            "POST /callback?code=x&state=expected HTTP/1.1\r\n\r\n",
            "garbage",
            "",
        ] {
            assert!(matches!(
                parse_callback(request, "expected"),
                Parsed::Ignore
            ));
        }
    }

    #[test]
    fn an_expired_token_is_refreshed_a_minute_before_it_expires() {
        let now = 1_000_000;
        assert!(needs_refresh(now, now - 1));
        assert!(needs_refresh(now, now));
        assert!(needs_refresh(now, now + 60));
        assert!(!needs_refresh(now, now + 61));
        assert!(!needs_refresh(now, now + 3600));
    }

    #[test]
    fn tokens_round_trip_with_the_tauri_field_names() {
        let tokens = StoredTokens {
            access_token: "ACCESS-SECRET".into(),
            refresh_token: Some("REFRESH-SECRET".into()),
            expires_at: 1_003_600,
            sub: Some("mafio".into()),
            preferred_username: Some("mafio".into()),
            name: Some("Maf".into()),
            email: Some("maf@example.com".into()),
            picture: Some("https://auth.example.com/avatar.png".into()),
        };
        let json = serde_json::to_string(&tokens).expect("json");
        assert!(json.contains("\"accessToken\""), "{json}");
        assert!(json.contains("\"refreshToken\""), "{json}");
        assert!(json.contains("\"expiresAt\""), "{json}");
        let back: StoredTokens = serde_json::from_str(&json).expect("back");
        assert_eq!(back, tokens);
    }

    #[test]
    fn the_account_panel_state_never_contains_tokens() {
        let account = Account {
            signed_in: true,
            name: Some("Maf".into()),
            email: Some("maf@example.com".into()),
            sub: Some("mafio".into()),
            picture: None,
        };
        assert_eq!(account.display_name(), Some("Maf"));
    }

    #[test]
    fn the_username_is_read_from_an_older_cached_token() {
        // A session stored before `preferredUsername` existed only has the
        // real name, but its access token still carries the username.
        let payload = base64_url(br#"{"sub":"mafio","preferred_username":"mafio","name":"Wesley Rose"}"#);
        let token = format!("header.{payload}.signature");
        assert_eq!(
            preferred_username_from_token(&token).as_deref(),
            Some("mafio")
        );

        let tokens = StoredTokens {
            access_token: token,
            refresh_token: None,
            expires_at: 0,
            sub: Some("mafio".into()),
            preferred_username: None,
            name: Some("Wesley Rose".into()),
            email: None,
            picture: None,
        };
        assert_eq!(preferred_username(&tokens).as_deref(), Some("mafio"));
    }

    #[test]
    fn a_stored_username_wins_over_the_real_name() {
        let tokens = StoredTokens {
            access_token: "not-a-jwt".into(),
            refresh_token: None,
            expires_at: 0,
            sub: Some("mafio".into()),
            preferred_username: Some("mafio".into()),
            name: Some("Wesley Rose".into()),
            email: None,
            picture: None,
        };
        assert_eq!(preferred_username(&tokens).as_deref(), Some("mafio"));
    }
}
