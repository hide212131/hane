//! Microsoft Graph sign-in for the OneDrive / SharePoint share links
//! (Issue #815, phase 2 step 1): the authorization code flow with PKCE and a
//! loopback redirect, the token exchange and refresh, and the token storage in
//! the OS credential store.
//!
//! Nothing here writes a token, an authorization code or a verifier to a log,
//! a status text or a file. The tokens live only in the credential store.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hane_ai::{CredentialRef, CredentialStore};

use crate::onedrive_link::percent_encode;

/// The client ID of Hane's own app registration. Empty until the registration
/// exists; the settings can override it (see [`effective_client_id`]).
pub const BUNDLED_CLIENT_ID: &str = "";

pub const AUTHORIZE_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
pub const TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
/// `Sites.ReadWrite.All` and `Sites.Read.All` are deliberately not requested
/// (the latter needs administrator consent in most tenants).
pub const SCOPES: &str = "Files.ReadWrite offline_access";
const ACCOUNT_URL: &str = "https://graph.microsoft.com/v1.0/me/drive?$select=owner";
/// The credential store namespace of the Graph tokens.
pub const TOKEN_SERVICE: &str = "com.hide212131.hane.onedrive";
const TOKEN_ENTRY: &str = "graph-token";
/// A token that expires within this many seconds is refreshed before use.
const REFRESH_MARGIN_SECS: u64 = 120;

// ---------------------------------------------------------------------------
// Settings: client ID and share scope
// ---------------------------------------------------------------------------

/// Where the client ID in effect comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientIdSource {
    Override,
    Bundled,
    Missing,
}

/// The client ID in effect: the override when it is set, otherwise the bundled
/// one. `None` when neither exists.
pub fn effective_client_id_with(bundled: &str, override_id: &str) -> Option<String> {
    let override_id = override_id.trim();
    let bundled = bundled.trim();
    if !override_id.is_empty() {
        Some(override_id.to_owned())
    } else if !bundled.is_empty() {
        Some(bundled.to_owned())
    } else {
        None
    }
}

pub fn effective_client_id(override_id: &str) -> Option<String> {
    effective_client_id_with(BUNDLED_CLIENT_ID, override_id)
}

pub fn client_id_source_with(bundled: &str, override_id: &str) -> ClientIdSource {
    if !override_id.trim().is_empty() {
        ClientIdSource::Override
    } else if !bundled.trim().is_empty() {
        ClientIdSource::Bundled
    } else {
        ClientIdSource::Missing
    }
}

pub fn client_id_source(override_id: &str) -> ClientIdSource {
    client_id_source_with(BUNDLED_CLIENT_ID, override_id)
}

/// Who a created share link is open to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShareScope {
    #[default]
    Organization,
    Anonymous,
}

impl ShareScope {
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "anonymous" => Self::Anonymous,
            _ => Self::Organization,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Organization => "organization",
            Self::Anonymous => "anonymous",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Organization => "組織内",
            Self::Anonymous => "リンクを知っている全員",
        }
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A sign-in or token problem. The texts never contain a token, a code or a
/// verifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    NoClientId,
    NoTransport,
    NotSignedIn,
    Cancelled,
    Timeout,
    Loopback(String),
    /// The sign-in page reported an error (only its error code is kept).
    Denied(String),
    StateMismatch,
    Http(String),
    /// The token endpoint refused the request (only its error code is kept).
    Token(String),
    BadResponse,
    Store(String),
    /// The stored sign-in belongs to another client ID.
    ClientIdChanged,
    /// The operating system's random source failed.
    Random,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoClientId => f.write_str("クライアント ID がないためサインインできません"),
            Self::NoTransport => f.write_str("通信経路が利用できないためサインインできません"),
            Self::NotSignedIn => f.write_str("サインインしていません"),
            Self::Cancelled => f.write_str("サインインを取り消しました"),
            Self::Timeout => f.write_str("サインインがタイムアウトしました"),
            Self::Loopback(reason) => {
                write!(f, "サインインの受け取りに失敗しました: {reason}")
            }
            Self::Denied(code) => write!(f, "サインインが完了しませんでした ({code})"),
            Self::StateMismatch => {
                f.write_str("サインインの応答を確認できませんでした (state の不一致)")
            }
            Self::Http(reason) => write!(f, "通信に失敗しました: {reason}"),
            Self::Token(code) => write!(f, "トークンを取得できませんでした ({code})"),
            Self::BadResponse => f.write_str("サインインの応答を解釈できませんでした"),
            Self::Store(reason) => {
                write!(f, "資格情報ストアを利用できませんでした: {reason}")
            }
            Self::ClientIdChanged => f.write_str(
                "サインイン後にクライアント ID が変わりました。サインインし直してください",
            ),
            Self::Random => f.write_str("乱数を生成できませんでした"),
        }
    }
}

impl std::error::Error for AuthError {}

// ---------------------------------------------------------------------------
// HTTP boundary
// ---------------------------------------------------------------------------

/// One HTTP answer: the status and the (small, UTF-8) body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphHttpReply {
    pub status: u16,
    pub body: String,
}

/// The two HTTPS calls the sign-in needs. The application connects it to its
/// own transport (proxy settings included); tests use a fake.
pub trait GraphHttp: Send + Sync {
    /// POSTs an `application/x-www-form-urlencoded` body.
    fn post_form(&self, url: &str, form: &str) -> Result<GraphHttpReply, String>;
    /// GETs a JSON document with a bearer token.
    fn get_json(&self, url: &str, bearer: &str) -> Result<GraphHttpReply, String>;
    /// POSTs a JSON document with a bearer token.
    fn post_json(&self, url: &str, bearer: &str, json: &str) -> Result<GraphHttpReply, String>;
}

// ---------------------------------------------------------------------------
// PKCE and encoding helpers
// ---------------------------------------------------------------------------

const BASE64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// base64url without padding (RFC 4648 section 5).
pub fn base64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = chunk.first().copied().unwrap_or(0);
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(first) << 16) | (u32::from(second) << 8) | u32::from(third);
        let index = |shift: u32| BASE64_URL[((n >> shift) & 63) as usize] as char;
        out.push(index(18));
        out.push(index(12));
        if chunk.len() > 1 {
            out.push(index(6));
        }
        if chunk.len() > 2 {
            out.push(index(0));
        }
    }
    out
}

/// SHA-256 (via `ring`). Only used for the PKCE challenge.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// `n` bytes from the operating system's cryptographic random source.
pub fn random_bytes(n: usize) -> Result<Vec<u8>, AuthError> {
    use ring::rand::SecureRandom;
    let mut out = vec![0u8; n];
    ring::rand::SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| AuthError::Random)?;
    Ok(out)
}

/// A random PKCE code verifier (43 characters of base64url).
pub fn generate_verifier() -> Result<String, AuthError> {
    Ok(base64url_encode(&random_bytes(32)?))
}

/// The S256 code challenge of `verifier` (RFC 7636 section 4.2).
pub fn code_challenge(verifier: &str) -> String {
    base64url_encode(&sha256(verifier.as_bytes()))
}

/// The authorization request URL.
pub fn authorize_url(
    client_id: &str,
    redirect_uri: &str,
    challenge: &str,
    state: &str,
) -> String {
    let query = form_body(&[
        ("client_id", client_id),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("response_mode", "query"),
        ("scope", SCOPES),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ]);
    format!("{AUTHORIZE_URL}?{query}")
}

/// `application/x-www-form-urlencoded` pairs.
pub fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Form / query decoding: `%XX` and `+` as a space.
pub(crate) fn percent_decode(text: &str) -> String {
    decode_percent(text, true)
}

/// URL path decoding: only `%XX`; a `+` is a literal plus.
pub(crate) fn percent_decode_path(text: &str) -> String {
    decode_percent(text, false)
}

fn decode_percent(text: &str, plus_is_space: bool) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(hex_value),
                bytes.get(index + 2).copied().and_then(hex_value),
            )
        {
            out.push(high * 16 + low);
            index += 3;
            continue;
        }
        out.push(if plus_is_space && byte == b'+' {
            b' '
        } else {
            byte
        });
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Loopback redirect
// ---------------------------------------------------------------------------

/// What one request to the loopback port means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redirect {
    Code(String),
    /// The sign-in page's error code.
    Failure(String),
    StateMismatch,
    /// Not the redirect (a favicon request, a probe, ...).
    Ignore,
}

pub(crate) fn sanitize_error_code(code: &str) -> String {
    let cleaned: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

/// Reads the request head of one loopback connection. The state is verified
/// before the code or the error is accepted.
pub fn parse_redirect(request_head: &str, expected_state: &str) -> Redirect {
    let line = request_head.lines().next().unwrap_or("");
    let mut parts = line.split(' ');
    if parts.next() != Some("GET") {
        return Redirect::Ignore;
    }
    let target = parts.next().unwrap_or("");
    let Some((_, query)) = target.split_once('?') else {
        return Redirect::Ignore;
    };
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "code" => code = Some(percent_decode(value)),
            "state" => state = Some(percent_decode(value)),
            "error" => error = Some(percent_decode(value)),
            _ => {}
        }
    }
    if code.is_none() && error.is_none() {
        return Redirect::Ignore;
    }
    if state.as_deref() != Some(expected_state) {
        return Redirect::StateMismatch;
    }
    if let Some(error) = error {
        return Redirect::Failure(sanitize_error_code(&error));
    }
    match code {
        Some(code) if !code.is_empty() => Redirect::Code(code),
        _ => Redirect::Failure("no_code".to_owned()),
    }
}

const PAGE_DONE: &str = "<!doctype html><meta charset=\"utf-8\"><title>Hane</title>\
<p>サインインを受け付けました。このタブを閉じて Hane に戻ってください。</p>";
const PAGE_FAILED: &str = "<!doctype html><meta charset=\"utf-8\"><title>Hane</title>\
<p>サインインを完了できませんでした。Hane に戻って状態を確認してください。</p>";

fn handle_connection(mut stream: TcpStream, expected_state: &str) -> Redirect {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut buffer = [0u8; 8192];
    let mut length = 0;
    // The read timeout bounds one read; this bounds a peer that trickles.
    let started = Instant::now();
    while length < buffer.len() && started.elapsed() < Duration::from_secs(3) {
        match stream.read(&mut buffer[length..]) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                length += read;
                if buffer[..length].windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    let head = String::from_utf8_lossy(&buffer[..length]).into_owned();
    let outcome = parse_redirect(&head, expected_state);
    let (status, body) = match &outcome {
        Redirect::Code(_) => ("200 OK", PAGE_DONE),
        Redirect::Ignore => ("404 Not Found", ""),
        Redirect::Failure(_) | Redirect::StateMismatch => ("400 Bad Request", PAGE_FAILED),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
    outcome
}

/// A listener on `127.0.0.1` with an ephemeral port that takes the redirect
/// once. The redirect URI names `localhost`, which is what an Entra "Mobile and
/// desktop" registration of `http://localhost` matches (the port is ignored
/// for loopback redirects).
pub struct LoopbackListener {
    listener: TcpListener,
    port: u16,
}

impl LoopbackListener {
    pub fn bind() -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        Ok(Self { listener, port })
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    /// Waits for the redirect and returns the authorization code. Requests
    /// that are not the redirect are answered with 404 and skipped; the first
    /// redirect (a code, an error or a wrong state) ends the wait.
    pub fn wait_for_code(
        &self,
        expected_state: &str,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<String, AuthError> {
        self.listener
            .set_nonblocking(true)
            .map_err(|error| AuthError::Loopback(error.to_string()))?;
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(AuthError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(AuthError::Timeout);
            }
            match self.listener.accept() {
                Ok((stream, _)) => match handle_connection(stream, expected_state) {
                    Redirect::Code(code) => return Ok(code),
                    Redirect::Failure(code) => return Err(AuthError::Denied(code)),
                    Redirect::StateMismatch => return Err(AuthError::StateMismatch),
                    Redirect::Ignore => {}
                },
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(AuthError::Loopback(error.to_string())),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

/// The token endpoint's answer.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenGrant {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
}

impl std::fmt::Debug for TokenGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenGrant")
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

/// Parses a token endpoint answer. An error answer keeps only its error code.
pub fn parse_token_response(status: u16, body: &str) -> Result<TokenGrant, AuthError> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| AuthError::BadResponse)?;
    if let Some(code) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(AuthError::Token(sanitize_error_code(code)));
    }
    if !(200..300).contains(&status) {
        return Err(AuthError::Token(format!("http_{status}")));
    }
    let access_token = value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or(AuthError::BadResponse)?
        .to_owned();
    let refresh_token = value
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    let expires_in = value
        .get("expires_in")
        .and_then(|expires| {
            expires
                .as_u64()
                .or_else(|| expires.as_str().and_then(|text| text.parse().ok()))
        })
        .ok_or(AuthError::BadResponse)?;
    Ok(TokenGrant {
        access_token,
        refresh_token,
        expires_in,
    })
}

/// What the credential store keeps: one JSON document.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredTokens {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds at which the access token expires.
    pub expires_at: u64,
    /// The account's display name; empty when it could not be read.
    pub account: String,
    /// The client ID the tokens were issued to. A refresh token only works for
    /// that client, and tokens of another client are never used.
    pub client_id: String,
}

impl std::fmt::Debug for StoredTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredTokens")
            .field("expires_at", &self.expires_at)
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

impl StoredTokens {
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "expires_at": self.expires_at,
            "account": self.account,
            "client_id": self.client_id,
        })
        .to_string()
    }

    pub fn from_json(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        Some(Self {
            access_token: value.get("access_token")?.as_str()?.to_owned(),
            refresh_token: value.get("refresh_token")?.as_str()?.to_owned(),
            expires_at: value.get("expires_at")?.as_u64()?,
            account: value
                .get("account")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            client_id: value
                .get("client_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
        })
    }

    /// The label shown next to the sign-out button.
    pub fn account_label(&self) -> String {
        if self.account.trim().is_empty() {
            "Microsoft アカウント".to_owned()
        } else {
            self.account.clone()
        }
    }

    pub fn is_fresh_at(&self, now: u64) -> bool {
        self.expires_at > now.saturating_add(REFRESH_MARGIN_SECS)
    }
}

/// Builds the stored tokens from a grant. A refresh answer may omit the
/// refresh token; the previous one then stays valid.
pub fn tokens_from_grant(
    grant: TokenGrant,
    now: u64,
    previous_refresh: Option<&str>,
    account: String,
    client_id: &str,
) -> Result<StoredTokens, AuthError> {
    let refresh_token = grant
        .refresh_token
        .or_else(|| previous_refresh.map(str::to_owned))
        .ok_or(AuthError::BadResponse)?;
    Ok(StoredTokens {
        access_token: grant.access_token,
        refresh_token,
        expires_at: now.saturating_add(grant.expires_in),
        account,
        client_id: client_id.to_owned(),
    })
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Characters of the token document per credential entry. The Windows
/// credential store keeps at most 2,560 bytes (1,280 UTF-16 units) per value,
/// and the document (two JWT-sized tokens) can exceed it.
const CHUNK_CHARS: usize = 500;
/// The first entry reads `hane-chunks:<count>:<first chunk>`; an entry without
/// the prefix is a whole document.
const CHUNK_HEADER: &str = "hane-chunks:";
/// More chunks than any real document needs; a larger count is corrupt.
const MAX_CHUNKS: usize = 64;
/// The two chunk slots a document alternates between.
const SLOT_A: &str = "a";
const SLOT_B: &str = "b";

/// The Graph tokens in the OS credential store, under their own service name.
/// There is no plaintext fallback.
///
/// Every clone shares one lock and one generation. The generation changes
/// whenever the signed-in identity is replaced or removed (a sign-in, a
/// sign-out); a token refresh or a sign-in that began under an older
/// generation is refused instead of resurrecting what was removed.
#[derive(Clone)]
pub struct TokenVault {
    store: Arc<dyn CredentialStore>,
    entry: CredentialRef,
    state: Arc<Mutex<u64>>,
}

impl TokenVault {
    pub fn new(store: Arc<dyn CredentialStore>) -> Self {
        Self {
            store,
            entry: CredentialRef::from_persisted(TOKEN_ENTRY),
            state: Arc::new(Mutex::new(0)),
        }
    }

    /// The vault in the OS credential store.
    pub fn os() -> Self {
        Self::new(Arc::new(hane_ai::OsCredentialStore::new(TOKEN_SERVICE)))
    }

    fn lock(&self) -> MutexGuard<'_, u64> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The entry of chunk `index` (1 and up) in slot `tag`. The legacy layout
    /// has an empty tag.
    fn chunk_ref(tag: &str, index: usize) -> CredentialRef {
        if tag.is_empty() {
            CredentialRef::from_persisted(format!("{TOKEN_ENTRY}-{index}"))
        } else {
            CredentialRef::from_persisted(format!("{TOKEN_ENTRY}-{tag}-{index}"))
        }
    }

    fn store_error(error: impl std::fmt::Display) -> AuthError {
        AuthError::Store(error.to_string())
    }

    /// The slot and the number of entries the stored document occupies (a
    /// legacy whole document counts 1, none 0). Unreadable entries count 0.
    fn stored_layout(&self) -> (&'static str, usize) {
        match self.store.get(&self.entry) {
            Ok(Some(text)) => match parse_chunk_header(&text) {
                Some((count, tag, _)) => (tag, count),
                None => ("", 1),
            },
            _ => ("", 0),
        }
    }

    fn write_locked(&self, tokens: &StoredTokens) -> Result<(), AuthError> {
        let json = tokens.to_json();
        let chars: Vec<char> = json.chars().collect();
        let chunks: Vec<String> = chars
            .chunks(CHUNK_CHARS)
            .map(|chunk| chunk.iter().collect())
            .collect();
        // Refused before anything is written: a document the loader would
        // reject must not replace a readable one.
        if chunks.len() > MAX_CHUNKS {
            return Err(Self::store_error("トークンが大きすぎます"));
        }
        let (previous_tag, previous) = self.stored_layout();
        // The new chunks go to the slot the stored document does not use, so
        // a failure part-way never mixes old and new chunks.
        let tag = if previous_tag == SLOT_A { SLOT_B } else { SLOT_A };
        for (index, chunk) in chunks.iter().enumerate().skip(1) {
            self.store
                .set(&Self::chunk_ref(tag, index), chunk)
                .map_err(Self::store_error)?;
        }
        // The first entry switches the slot, and goes last, so a failure
        // part-way leaves the old document readable.
        let first = format!("{CHUNK_HEADER}{}:{tag}:{}", chunks.len(), chunks[0]);
        self.store
            .set(&self.entry, &first)
            .map_err(Self::store_error)?;
        for index in 1..previous {
            let _ = self.store.delete(&Self::chunk_ref(previous_tag, index));
        }
        Ok(())
    }

    fn load_locked(&self) -> Result<Option<StoredTokens>, AuthError> {
        let Some(first) = self.store.get(&self.entry).map_err(Self::store_error)? else {
            return Ok(None);
        };
        let Some((count, tag, head)) = parse_chunk_header(&first) else {
            return Ok(StoredTokens::from_json(&first));
        };
        let mut json = head.to_owned();
        for index in 1..count {
            match self
                .store
                .get(&Self::chunk_ref(tag, index))
                .map_err(Self::store_error)?
            {
                Some(chunk) => json.push_str(&chunk),
                None => return Ok(None),
            }
        }
        Ok(StoredTokens::from_json(&json))
    }

    fn clear_locked(&self) -> Result<(), AuthError> {
        let (tag, count) = self.stored_layout();
        let mut result = self
            .store
            .delete(&self.entry)
            .map_err(Self::store_error);
        for index in 1..count {
            if let Err(error) = self.store.delete(&Self::chunk_ref(tag, index))
                && result.is_ok()
            {
                result = Err(Self::store_error(error));
            }
        }
        if count == 0 {
            // No readable first entry (never written, or a previous removal
            // failed part-way): sweep every known chunk key so no fragment
            // stays behind.
            for tag in ["", SLOT_A, SLOT_B] {
                for index in 1..MAX_CHUNKS {
                    let _ = self.store.delete(&Self::chunk_ref(tag, index));
                }
            }
        }
        result
    }

    /// The generation now; a sign-in remembers it before it waits.
    pub fn generation(&self) -> u64 {
        *self.lock()
    }

    /// Stores tokens as a new identity (an unconditional sign-in write).
    pub fn save(&self, tokens: &StoredTokens) -> Result<(), AuthError> {
        let mut generation = self.lock();
        self.write_locked(tokens)?;
        *generation = generation.wrapping_add(1);
        Ok(())
    }

    /// Stores the tokens of a sign-in that began under `generation`. Refused
    /// when the vault changed since or `wanted` (checked under the lock) says
    /// the attempt was withdrawn.
    pub fn save_sign_in(
        &self,
        generation: u64,
        wanted: &dyn Fn() -> bool,
        tokens: &StoredTokens,
    ) -> Result<(), AuthError> {
        self.save_sign_in_tracked(generation, wanted, tokens, &Mutex::new(None))
    }

    /// Like [`Self::save_sign_in`], and records the generation the write
    /// produced in `saved` (under the vault lock), so the attempt's own write
    /// can be withdrawn later with [`Self::discard_sign_in`].
    pub fn save_sign_in_tracked(
        &self,
        generation: u64,
        wanted: &dyn Fn() -> bool,
        tokens: &StoredTokens,
        saved: &Mutex<Option<u64>>,
    ) -> Result<(), AuthError> {
        let mut current = self.lock();
        if *current != generation || !wanted() {
            return Err(AuthError::Cancelled);
        }
        self.write_locked(tokens)?;
        *current = current.wrapping_add(1);
        *saved.lock().unwrap_or_else(PoisonError::into_inner) = Some(*current);
        Ok(())
    }

    /// Removes the tokens a cancelled sign-in saved. Nothing is removed when
    /// the attempt saved nothing or the vault has changed since (another
    /// sign-in's tokens stay).
    pub fn discard_sign_in(&self, saved: &Mutex<Option<u64>>) -> Result<(), AuthError> {
        let mut current = self.lock();
        let recorded = saved.lock().unwrap_or_else(PoisonError::into_inner).take();
        if recorded != Some(*current) {
            return Ok(());
        }
        *current = current.wrapping_add(1);
        self.clear_locked()
    }

    /// Stores refreshed tokens of the identity read under `generation`.
    /// Refused after a sign-out or a new sign-in.
    pub fn save_refreshed(
        &self,
        generation: u64,
        tokens: &StoredTokens,
    ) -> Result<(), AuthError> {
        let current = self.lock();
        if *current != generation {
            return Err(AuthError::NotSignedIn);
        }
        self.write_locked(tokens)
    }

    /// `Ok(None)` when nobody is signed in (or the entry is unreadable).
    pub fn load(&self) -> Result<Option<StoredTokens>, AuthError> {
        let _guard = self.lock();
        self.load_locked()
    }

    /// The stored tokens with the generation they were read under.
    pub fn snapshot(&self) -> Result<Option<(u64, StoredTokens)>, AuthError> {
        let guard = self.lock();
        Ok(self.load_locked()?.map(|tokens| (*guard, tokens)))
    }

    /// Sign-out: removes the entry.
    pub fn clear(&self) -> Result<(), AuthError> {
        let mut generation = self.lock();
        *generation = generation.wrapping_add(1);
        self.clear_locked()
    }
}

/// `(count, first chunk)` of a chunked first entry.
fn parse_chunk_header(text: &str) -> Option<(usize, &'static str, &str)> {
    let rest = text.strip_prefix(CHUNK_HEADER)?;
    let (count, rest) = rest.split_once(':')?;
    let count: usize = count.parse().ok()?;
    if !(1..=MAX_CHUNKS).contains(&count) {
        return None;
    }
    // `<tag>:<first chunk>`; the first entry of the legacy layout has no tag.
    if let Some(head) = rest.strip_prefix("a:") {
        return Some((count, SLOT_A, head));
    }
    if let Some(head) = rest.strip_prefix("b:") {
        return Some((count, SLOT_B, head));
    }
    Some((count, "", rest))
}

fn http_error(reason: String) -> AuthError {
    AuthError::Http(reason)
}

/// Exchanges an authorization code for tokens.
pub fn exchange_code(
    http: &dyn GraphHttp,
    client_id: &str,
    redirect_uri: &str,
    code: &str,
    verifier: &str,
) -> Result<TokenGrant, AuthError> {
    let form = form_body(&[
        ("client_id", client_id),
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
        ("scope", SCOPES),
    ]);
    let reply = http.post_form(TOKEN_URL, &form).map_err(http_error)?;
    parse_token_response(reply.status, &reply.body)
}

/// Exchanges a refresh token for new tokens.
pub fn refresh_tokens(
    http: &dyn GraphHttp,
    client_id: &str,
    refresh_token: &str,
) -> Result<TokenGrant, AuthError> {
    let form = form_body(&[
        ("client_id", client_id),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("scope", SCOPES),
    ]);
    let reply = http.post_form(TOKEN_URL, &form).map_err(http_error)?;
    parse_token_response(reply.status, &reply.body)
}

/// The signed-in user's display name, read from the drive owner. Best effort:
/// any failure gives `None` and the sign-in still succeeds.
pub fn fetch_account_name(http: &dyn GraphHttp, access_token: &str) -> Option<String> {
    let reply = http.get_json(ACCOUNT_URL, access_token).ok()?;
    if !(200..300).contains(&reply.status) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&reply.body).ok()?;
    let name = value
        .get("owner")?
        .get("user")?
        .get("displayName")?
        .as_str()?
        .trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// An access token that is valid now: the stored one, or a refreshed one
/// (saved again) when it expires soon.
pub fn valid_access_token(
    http: &dyn GraphHttp,
    vault: &TokenVault,
    client_id: &str,
    now: u64,
) -> Result<String, AuthError> {
    let (generation, tokens) = vault.snapshot()?.ok_or(AuthError::NotSignedIn)?;
    // Tokens of another client ID are neither used nor sent for a refresh.
    if tokens.client_id != client_id {
        return Err(AuthError::ClientIdChanged);
    }
    if tokens.is_fresh_at(now) {
        return Ok(tokens.access_token);
    }
    let grant = refresh_tokens(http, client_id, &tokens.refresh_token)?;
    let refreshed = tokens_from_grant(
        grant,
        now,
        Some(&tokens.refresh_token),
        tokens.account,
        client_id,
    )?;
    // Refused when the user signed out (or in again) while the refresh ran.
    vault.save_refreshed(generation, &refreshed)?;
    Ok(refreshed.access_token)
}

// ---------------------------------------------------------------------------
// Sign-in
// ---------------------------------------------------------------------------

/// One sign-in in progress: the loopback port is open and the authorization
/// URL is ready to be opened in the browser.
pub struct SignInAttempt {
    listener: LoopbackListener,
    client_id: String,
    verifier: String,
    state: String,
    redirect_uri: String,
    authorize_url: String,
    cancel: Arc<AtomicBool>,
    saved: Arc<Mutex<Option<u64>>>,
}

impl SignInAttempt {
    pub fn begin(client_id: &str) -> Result<Self, AuthError> {
        if client_id.trim().is_empty() {
            return Err(AuthError::NoClientId);
        }
        let listener =
            LoopbackListener::bind().map_err(|error| AuthError::Loopback(error.to_string()))?;
        let verifier = generate_verifier()?;
        let state = base64url_encode(&random_bytes(16)?);
        let redirect_uri = listener.redirect_uri();
        let authorize_url = authorize_url(
            client_id,
            &redirect_uri,
            &code_challenge(&verifier),
            &state,
        );
        Ok(Self {
            listener,
            client_id: client_id.to_owned(),
            verifier,
            state,
            redirect_uri,
            authorize_url,
            cancel: Arc::new(AtomicBool::new(false)),
            saved: Arc::new(Mutex::new(None)),
        })
    }

    /// The URL to open in the browser.
    pub fn authorize_url(&self) -> &str {
        &self.authorize_url
    }

    /// Setting this flag ends the wait with [`AuthError::Cancelled`].
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// The generation this attempt's own save produced, once it saved. Pass it
    /// to [`TokenVault::discard_sign_in`] after setting the cancel flag.
    pub fn saved_handle(&self) -> Arc<Mutex<Option<u64>>> {
        Arc::clone(&self.saved)
    }

    /// Waits for the redirect, exchanges the code, stores the tokens and
    /// returns them. Blocks; call it off the UI thread.
    pub fn complete(
        self,
        http: &dyn GraphHttp,
        vault: &TokenVault,
        timeout: Duration,
    ) -> Result<StoredTokens, AuthError> {
        // A sign-out (or another sign-in) during the wait changes the
        // generation, and this attempt then stores nothing.
        let generation = vault.generation();
        let code = self
            .listener
            .wait_for_code(&self.state, timeout, &self.cancel)?;
        if self.cancel.load(Ordering::SeqCst) {
            return Err(AuthError::Cancelled);
        }
        let grant = exchange_code(
            http,
            &self.client_id,
            &self.redirect_uri,
            &code,
            &self.verifier,
        )?;
        let account = fetch_account_name(http, &grant.access_token).unwrap_or_default();
        let tokens = tokens_from_grant(grant, unix_now(), None, account, &self.client_id)?;
        // The cancel flag is read under the vault lock, so a cancellation or
        // sign-out cannot slip in between the check and the write.
        vault.save_sign_in_tracked(
            generation,
            &|| !self.cancel.load(Ordering::SeqCst),
            &tokens,
            &self.saved,
        )?;
        Ok(tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hane_ai::{FakeCredentialStore, UnavailableCredentialStore};
    use std::sync::Mutex;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn sha256_matches_the_standard_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Two blocks after padding.
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn pkce_challenge_matches_the_rfc_7636_vector() {
        assert_eq!(
            code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn base64url_has_no_padding_and_uses_the_url_alphabet() {
        assert_eq!(base64url_encode(b""), "");
        assert_eq!(base64url_encode(b"f"), "Zg");
        assert_eq!(base64url_encode(b"fo"), "Zm8");
        assert_eq!(base64url_encode(b"foo"), "Zm9v");
        assert_eq!(base64url_encode(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn verifiers_are_long_enough_and_differ() {
        let first = generate_verifier().unwrap();
        let second = generate_verifier().unwrap();
        assert_eq!(first.len(), 43);
        assert_ne!(first, second);
        assert!(
            first
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn the_authorize_url_carries_every_parameter_encoded() {
        let url = authorize_url("client-1", "http://127.0.0.1:5050", "CHALLENGE", "st ate");
        assert!(url.starts_with(
            "https://login.microsoftonline.com/common/oauth2/v2.0/authorize?"
        ));
        assert!(url.contains("client_id=client-1"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A5050"));
        assert!(url.contains("scope=Files.ReadWrite%20offline_access"));
        assert!(url.contains("state=st%20ate"));
        assert!(url.contains("code_challenge=CHALLENGE"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(!url.contains("Sites.ReadWrite"));
    }

    #[test]
    fn client_id_resolution_prefers_the_override() {
        assert_eq!(effective_client_id_with("bundled", "mine"), Some("mine".into()));
        assert_eq!(
            effective_client_id_with("bundled", "  "),
            Some("bundled".into())
        );
        assert_eq!(effective_client_id_with("", " mine "), Some("mine".into()));
        assert_eq!(effective_client_id_with("", ""), None);
        assert_eq!(client_id_source_with("b", "o"), ClientIdSource::Override);
        assert_eq!(client_id_source_with("b", ""), ClientIdSource::Bundled);
        assert_eq!(client_id_source_with("", ""), ClientIdSource::Missing);
    }

    #[test]
    fn the_bundled_client_id_is_empty_until_an_app_is_registered() {
        assert_eq!(BUNDLED_CLIENT_ID, "");
        assert_eq!(effective_client_id(""), None);
    }

    #[test]
    fn share_scope_defaults_to_organization() {
        assert_eq!(ShareScope::default(), ShareScope::Organization);
        assert_eq!(ShareScope::parse(""), ShareScope::Organization);
        assert_eq!(ShareScope::parse("organization"), ShareScope::Organization);
        assert_eq!(ShareScope::parse("users"), ShareScope::Organization);
        assert_eq!(ShareScope::parse("anonymous"), ShareScope::Anonymous);
        assert_eq!(ShareScope::parse(" anonymous "), ShareScope::Anonymous);
        assert_eq!(ShareScope::Anonymous.as_str(), "anonymous");
        assert_eq!(ShareScope::Organization.as_str(), "organization");
    }

    #[test]
    fn redirect_parsing_checks_the_state_first() {
        let head = "GET /?code=ab%2Bc&state=S1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert_eq!(parse_redirect(head, "S1"), Redirect::Code("ab+c".to_owned()));
        assert_eq!(parse_redirect(head, "other"), Redirect::StateMismatch);
        let no_state = "GET /?code=x HTTP/1.1\r\n\r\n";
        assert_eq!(parse_redirect(no_state, "S1"), Redirect::StateMismatch);
        let denied = "GET /?error=access_denied&error_description=No&state=S1 HTTP/1.1\r\n\r\n";
        assert_eq!(
            parse_redirect(denied, "S1"),
            Redirect::Failure("access_denied".to_owned())
        );
        assert_eq!(
            parse_redirect("GET /favicon.ico HTTP/1.1\r\n\r\n", "S1"),
            Redirect::Ignore
        );
        assert_eq!(
            parse_redirect("POST /?code=x&state=S1 HTTP/1.1\r\n\r\n", "S1"),
            Redirect::Ignore
        );
    }

    #[test]
    fn the_loopback_listener_takes_the_redirect_once() {
        let listener = LoopbackListener::bind().expect("bind");
        let uri = listener.redirect_uri();
        assert!(uri.starts_with("http://localhost:"));
        let port: u16 = uri.rsplit(':').next().unwrap().parse().unwrap();
        let client = std::thread::spawn(move || {
            for target in ["/favicon.ico", "/?code=the-code&state=ST"] {
                let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                write!(stream, "GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
                let mut answer = String::new();
                let _ = stream.read_to_string(&mut answer);
            }
        });
        let cancel = AtomicBool::new(false);
        let code = listener
            .wait_for_code("ST", Duration::from_secs(10), &cancel)
            .expect("code");
        assert_eq!(code, "the-code");
        client.join().unwrap();
    }

    #[test]
    fn the_loopback_wait_ends_on_timeout_and_on_cancel() {
        let listener = LoopbackListener::bind().expect("bind");
        let cancel = AtomicBool::new(false);
        assert_eq!(
            listener.wait_for_code("S", Duration::from_millis(80), &cancel),
            Err(AuthError::Timeout)
        );
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(
            listener.wait_for_code("S", Duration::from_secs(5), &cancel),
            Err(AuthError::Cancelled)
        );
    }

    #[test]
    fn token_responses_are_parsed() {
        let grant = parse_token_response(
            200,
            r#"{"token_type":"Bearer","access_token":"AT","refresh_token":"RT","expires_in":3599}"#,
        )
        .unwrap();
        assert_eq!(grant.access_token, "AT");
        assert_eq!(grant.refresh_token.as_deref(), Some("RT"));
        assert_eq!(grant.expires_in, 3599);

        let without_refresh =
            parse_token_response(200, r#"{"access_token":"AT","expires_in":"60"}"#).unwrap();
        assert_eq!(without_refresh.refresh_token, None);
        assert_eq!(without_refresh.expires_in, 60);
    }

    #[test]
    fn bad_token_responses_keep_only_the_error_code() {
        let error = parse_token_response(
            400,
            r#"{"error":"invalid_grant","error_description":"secret detail AT=zzz"}"#,
        )
        .unwrap_err();
        assert_eq!(error, AuthError::Token("invalid_grant".to_owned()));
        assert!(!error.to_string().contains("zzz"));
        assert_eq!(
            parse_token_response(200, "not json"),
            Err(AuthError::BadResponse)
        );
        assert_eq!(
            parse_token_response(200, r#"{"expires_in":10}"#),
            Err(AuthError::BadResponse)
        );
        assert_eq!(
            parse_token_response(500, r#"{"access_token":"AT","expires_in":10}"#),
            Err(AuthError::Token("http_500".to_owned()))
        );
    }

    #[test]
    fn a_refresh_answer_without_a_refresh_token_keeps_the_old_one() {
        let grant = TokenGrant {
            access_token: "NEW".into(),
            refresh_token: None,
            expires_in: 100,
        };
        let tokens =
            tokens_from_grant(grant.clone(), 1000, Some("OLD"), "A".into(), "cid").unwrap();
        assert_eq!(tokens.refresh_token, "OLD");
        assert_eq!(tokens.expires_at, 1100);
        assert_eq!(tokens.client_id, "cid");
        assert_eq!(
            tokens_from_grant(grant, 1000, None, String::new(), "cid"),
            Err(AuthError::BadResponse)
        );
    }

    #[test]
    fn the_token_vault_round_trips_and_signs_out() {
        let vault = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        assert_eq!(vault.load().unwrap(), None);
        let tokens = StoredTokens {
            access_token: "AT".into(),
            refresh_token: "RT".into(),
            expires_at: 12345,
            account: "山田 太郎".into(),
            client_id: "cid".into(),
        };
        vault.save(&tokens).unwrap();
        assert_eq!(vault.load().unwrap(), Some(tokens));
        vault.clear().unwrap();
        assert_eq!(vault.load().unwrap(), None);
        // Signing out twice is not an error.
        vault.clear().unwrap();
    }

    #[test]
    fn a_document_over_the_per_value_limit_is_stored_in_chunks() {
        let store = Arc::new(FakeCredentialStore::new());
        let vault = TokenVault::new(store.clone());
        let long = StoredTokens {
            access_token: "a".repeat(3000),
            refresh_token: "r".repeat(2000),
            expires_at: 9,
            account: "山田 太郎".repeat(100),
            client_id: "cid".into(),
        };
        vault.save(&long).unwrap();
        let first = store.get(&CredentialRef::from_persisted(TOKEN_ENTRY)).unwrap().unwrap();
        assert!(first.chars().count() < 1280);
        assert_eq!(vault.load().unwrap(), Some(long));

        // A shorter document leaves no stale chunk behind and signing out
        // removes every entry.
        let short = StoredTokens {
            access_token: "a".into(),
            refresh_token: "r".into(),
            expires_at: 1,
            account: String::new(),
            client_id: "cid".into(),
        };
        vault.save(&short).unwrap();
        assert_eq!(vault.load().unwrap(), Some(short));
        assert_eq!(
            store
                .get(&CredentialRef::from_persisted(format!("{TOKEN_ENTRY}-a-1")))
                .unwrap(),
            None
        );
        vault.clear().unwrap();
        assert_eq!(vault.load().unwrap(), None);
    }

    #[test]
    fn a_failed_chunked_save_keeps_the_old_document_readable() {
        let store = Arc::new(FakeCredentialStore::new());
        let vault = TokenVault::new(store.clone());
        let old = StoredTokens {
            access_token: "a".repeat(1500),
            refresh_token: "r".into(),
            expires_at: 1,
            account: String::new(),
            client_id: "cid".into(),
        };
        vault.save(&old).unwrap();
        // A partial write of a new document (chunks without the switched
        // first entry) does not disturb the stored one.
        store
            .set(&TokenVault::chunk_ref(SLOT_B, 1), "garbage")
            .unwrap();
        assert_eq!(vault.load().unwrap(), Some(old.clone()));
        let newer = StoredTokens {
            access_token: "b".repeat(1500),
            ..old
        };
        vault.save(&newer).unwrap();
        assert_eq!(vault.load().unwrap(), Some(newer));
    }

    #[test]
    fn a_document_over_the_chunk_limit_is_refused_before_writing() {
        let vault = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        let small = StoredTokens {
            access_token: "a".into(),
            refresh_token: "r".into(),
            expires_at: 1,
            account: String::new(),
            client_id: "cid".into(),
        };
        vault.save(&small).unwrap();
        let huge = StoredTokens {
            access_token: "a".repeat(CHUNK_CHARS * MAX_CHUNKS),
            ..small.clone()
        };
        assert!(matches!(vault.save(&huge), Err(AuthError::Store(_))));
        assert_eq!(vault.load().unwrap(), Some(small));
    }

    #[test]
    fn sign_out_sweeps_fragments_left_without_a_first_entry() {
        let store = Arc::new(FakeCredentialStore::new());
        let vault = TokenVault::new(store.clone());
        let fragment = TokenVault::chunk_ref(SLOT_A, 2);
        store.set(&fragment, "left over").unwrap();
        vault.clear().unwrap();
        assert_eq!(store.get(&fragment).unwrap(), None);
    }

    #[test]
    fn discarding_a_cancelled_sign_in_removes_only_its_own_tokens() {
        let vault = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        let tokens = StoredTokens {
            access_token: "AT".into(),
            refresh_token: "RT".into(),
            expires_at: 1,
            account: String::new(),
            client_id: "cid".into(),
        };
        let saved = Mutex::new(None);
        let started = vault.generation();
        vault
            .save_sign_in_tracked(started, &|| true, &tokens, &saved)
            .unwrap();
        vault.discard_sign_in(&saved).unwrap();
        assert_eq!(vault.load().unwrap(), None);

        // Another attempt saved after this one: its tokens stay.
        let first = Mutex::new(None);
        let started = vault.generation();
        vault
            .save_sign_in_tracked(started, &|| true, &tokens, &first)
            .unwrap();
        vault.save(&tokens).unwrap();
        vault.discard_sign_in(&first).unwrap();
        assert_eq!(vault.load().unwrap(), Some(tokens));
        // An attempt that saved nothing removes nothing.
        vault.discard_sign_in(&Mutex::new(None)).unwrap();
        assert!(vault.load().unwrap().is_some());
    }

    #[test]
    fn a_sign_out_during_a_refresh_or_sign_in_is_not_undone() {
        let vault = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        let tokens = StoredTokens {
            access_token: "AT".into(),
            refresh_token: "RT".into(),
            expires_at: 1,
            account: String::new(),
            client_id: "cid".into(),
        };
        vault.save(&tokens).unwrap();
        let (generation, _) = vault.snapshot().unwrap().unwrap();
        vault.clear().unwrap();
        assert_eq!(
            vault.save_refreshed(generation, &tokens),
            Err(AuthError::NotSignedIn)
        );
        assert_eq!(vault.load().unwrap(), None);

        let started = vault.generation();
        vault.clear().unwrap();
        assert_eq!(
            vault.save_sign_in(started, &|| true, &tokens),
            Err(AuthError::Cancelled)
        );
        let started = vault.generation();
        assert_eq!(
            vault.save_sign_in(started, &|| false, &tokens),
            Err(AuthError::Cancelled)
        );
        assert_eq!(vault.load().unwrap(), None);
        vault.save_sign_in(started, &|| true, &tokens).unwrap();
        assert!(vault.load().unwrap().is_some());
    }

    #[test]
    fn tokens_of_another_client_id_are_not_used_or_refreshed() {
        let vault = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        vault
            .save(&StoredTokens {
                access_token: "AT".into(),
                refresh_token: "RT".into(),
                expires_at: 1_000_000,
                account: String::new(),
                client_id: "old".into(),
            })
            .unwrap();
        let http = FakeHttp::default();
        assert_eq!(
            valid_access_token(&http, &vault, "new", 10),
            Err(AuthError::ClientIdChanged)
        );
        assert!(http.posts.lock().unwrap().is_empty());
    }

    #[test]
    fn path_decoding_keeps_a_literal_plus() {
        assert_eq!(percent_decode_path("Work+Notes%20a"), "Work+Notes a");
        assert_eq!(percent_decode("Work+Notes%20a"), "Work Notes a");
    }

    #[test]
    fn an_unavailable_store_is_an_explicit_error() {
        let vault = TokenVault::new(Arc::new(UnavailableCredentialStore));
        let tokens = StoredTokens {
            access_token: "AT".into(),
            refresh_token: "RT".into(),
            expires_at: 1,
            account: String::new(),
            client_id: String::new(),
        };
        let error = vault.save(&tokens).unwrap_err();
        assert!(matches!(error, AuthError::Store(_)));
        assert!(!error.to_string().contains("AT"));
    }

    #[test]
    fn debug_output_never_shows_a_token() {
        let tokens = StoredTokens {
            access_token: "SECRET-AT".into(),
            refresh_token: "SECRET-RT".into(),
            expires_at: 1,
            account: "a".into(),
            client_id: "c".into(),
        };
        assert!(!format!("{tokens:?}").contains("SECRET"));
        let grant = TokenGrant {
            access_token: "SECRET-AT".into(),
            refresh_token: Some("SECRET-RT".into()),
            expires_in: 1,
        };
        assert!(!format!("{grant:?}").contains("SECRET"));
    }

    #[derive(Default)]
    struct FakeHttp {
        posts: Mutex<Vec<(String, String)>>,
        post_answers: Mutex<Vec<Result<GraphHttpReply, String>>>,
        account_body: Option<String>,
    }

    impl GraphHttp for FakeHttp {
        fn post_form(&self, url: &str, form: &str) -> Result<GraphHttpReply, String> {
            self.posts
                .lock()
                .unwrap()
                .push((url.to_owned(), form.to_owned()));
            self.post_answers.lock().unwrap().remove(0)
        }

        fn post_json(
            &self,
            _url: &str,
            _bearer: &str,
            _json: &str,
        ) -> Result<GraphHttpReply, String> {
            Err("unused".to_owned())
        }

        fn get_json(&self, _url: &str, _bearer: &str) -> Result<GraphHttpReply, String> {
            match &self.account_body {
                Some(body) => Ok(GraphHttpReply {
                    status: 200,
                    body: body.clone(),
                }),
                None => Err("offline".to_owned()),
            }
        }
    }

    fn reply(status: u16, body: &str) -> Result<GraphHttpReply, String> {
        Ok(GraphHttpReply {
            status,
            body: body.to_owned(),
        })
    }

    #[test]
    fn the_code_exchange_posts_the_pkce_verifier() {
        let http = FakeHttp {
            post_answers: Mutex::new(vec![reply(
                200,
                r#"{"access_token":"AT","refresh_token":"RT","expires_in":3600}"#,
            )]),
            ..FakeHttp::default()
        };
        let grant =
            exchange_code(&http, "cid", "http://127.0.0.1:1", "CODE", "VERIFIER").unwrap();
        assert_eq!(grant.access_token, "AT");
        let posts = http.posts.lock().unwrap();
        assert_eq!(posts[0].0, TOKEN_URL);
        assert!(posts[0].1.contains("grant_type=authorization_code"));
        assert!(posts[0].1.contains("code=CODE"));
        assert!(posts[0].1.contains("code_verifier=VERIFIER"));
        assert!(posts[0].1.contains("client_id=cid"));
    }

    #[test]
    fn an_expiring_token_is_refreshed_and_saved() {
        let vault = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        vault
            .save(&StoredTokens {
                access_token: "OLD-AT".into(),
                refresh_token: "OLD-RT".into(),
                expires_at: 1_000,
                account: "A".into(),
                client_id: "cid".into(),
            })
            .unwrap();
        let http = FakeHttp {
            post_answers: Mutex::new(vec![reply(
                200,
                r#"{"access_token":"NEW-AT","expires_in":3600}"#,
            )]),
            ..FakeHttp::default()
        };
        // Far from expiry: no request at all.
        assert_eq!(valid_access_token(&http, &vault, "cid", 100).unwrap(), "OLD-AT");
        assert!(http.posts.lock().unwrap().is_empty());
        // Within the margin: refreshed.
        assert_eq!(
            valid_access_token(&http, &vault, "cid", 950).unwrap(),
            "NEW-AT"
        );
        let posts = http.posts.lock().unwrap();
        assert!(posts[0].1.contains("grant_type=refresh_token"));
        assert!(posts[0].1.contains("refresh_token=OLD-RT"));
        let saved = vault.load().unwrap().unwrap();
        assert_eq!(saved.access_token, "NEW-AT");
        assert_eq!(saved.refresh_token, "OLD-RT");
        assert_eq!(saved.account, "A");
        assert_eq!(saved.expires_at, 950 + 3600);
    }

    #[test]
    fn a_missing_sign_in_is_reported() {
        let vault = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        let http = FakeHttp::default();
        assert_eq!(
            valid_access_token(&http, &vault, "cid", 1),
            Err(AuthError::NotSignedIn)
        );
    }

    #[test]
    fn the_account_name_is_read_from_the_drive_owner() {
        let http = FakeHttp {
            account_body: Some(r#"{"owner":{"user":{"displayName":"山田 太郎"}}}"#.into()),
            ..FakeHttp::default()
        };
        assert_eq!(fetch_account_name(&http, "AT"), Some("山田 太郎".to_owned()));
        let offline = FakeHttp::default();
        assert_eq!(fetch_account_name(&offline, "AT"), None);
    }

    #[test]
    fn sign_in_needs_a_client_id() {
        assert!(matches!(SignInAttempt::begin(" "), Err(AuthError::NoClientId)));
    }

    #[test]
    fn a_full_sign_in_stores_the_tokens() {
        let attempt = SignInAttempt::begin("cid").expect("begin");
        let url = attempt.authorize_url().to_owned();
        let state = url
            .split('&')
            .find_map(|pair| pair.strip_prefix("state="))
            .expect("state")
            .to_owned();
        let port: u16 = url
            .split("localhost%3A")
            .nth(1)
            .and_then(|rest| rest.split('&').next())
            .and_then(|port| port.parse().ok())
            .expect("port");
        let browser = std::thread::spawn(move || {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            write!(
                stream,
                "GET /?code=THE-CODE&state={state} HTTP/1.1\r\nHost: x\r\n\r\n"
            )
            .unwrap();
            let mut answer = String::new();
            let _ = stream.read_to_string(&mut answer);
        });
        let http = FakeHttp {
            post_answers: Mutex::new(vec![reply(
                200,
                r#"{"access_token":"AT","refresh_token":"RT","expires_in":3600}"#,
            )]),
            account_body: Some(r#"{"owner":{"user":{"displayName":"Taro"}}}"#.into()),
            ..FakeHttp::default()
        };
        let vault = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        let tokens = attempt
            .complete(&http, &vault, Duration::from_secs(10))
            .expect("signed in");
        browser.join().unwrap();
        assert_eq!(tokens.account, "Taro");
        assert_eq!(vault.load().unwrap(), Some(tokens));
        assert!(http.posts.lock().unwrap()[0].1.contains("code=THE-CODE"));
    }
}
