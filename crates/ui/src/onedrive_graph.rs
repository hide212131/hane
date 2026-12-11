//! Microsoft Graph sign-in for the OneDrive / SharePoint share links
//! (Issue #815, phase 2 step 1): the authorization code flow with PKCE and a
//! loopback redirect, the token exchange and refresh, and the token storage in
//! the OS credential store.
//!
//! Nothing here writes a token, an authorization code or a verifier to a log,
//! a status text or a file. The tokens live only in the credential store.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hane_ai::{CredentialRef, CredentialStore};

use crate::onedrive_link::percent_encode;

/// The client ID of Hane's own app registration. Empty until the registration
/// exists; the settings can override it (see [`effective_client_id`]).
pub const BUNDLED_CLIENT_ID: &str = "";

pub const AUTHORIZE_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
pub const TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
/// `Sites.ReadWrite.All` is deliberately not requested.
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

const SHA256_K: [u32; 64] = [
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

/// SHA-256 (FIPS 180-4). Only used for the PKCE challenge, whose input is a
/// short ASCII string.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    let bit_length = u64::try_from(data.len()).unwrap_or(u64::MAX).wrapping_mul(8);
    message.extend_from_slice(&bit_length.to_be_bytes());

    for block in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (index, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for (constant, word) in SHA256_K.iter().zip(w.iter()) {
            let big_s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(big_s1)
                .wrapping_add(choice)
                .wrapping_add(*constant)
                .wrapping_add(*word);
            let big_s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = big_s0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut digest = [0u8; 32];
    for (chunk, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// `n` unpredictable bytes. The seed of `RandomState` comes from the
/// operating system's random source and differs per call; it is mixed with the
/// clock and the process ID.
pub fn random_bytes(n: usize) -> Vec<u8> {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let mut out = Vec::with_capacity(n + 8);
    let mut counter = 0u64;
    while out.len() < n {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(counter);
        hasher.write_u128(nanos);
        hasher.write_u32(std::process::id());
        out.extend_from_slice(&hasher.finish().to_le_bytes());
        counter += 1;
    }
    out.truncate(n);
    out
}

/// A random PKCE code verifier (43 characters of base64url).
pub fn generate_verifier() -> String {
    base64url_encode(&random_bytes(32))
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

pub(crate) fn percent_decode(text: &str) -> String {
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
        out.push(if byte == b'+' { b' ' } else { byte });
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
    while length < buffer.len() {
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
/// once.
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
        format!("http://127.0.0.1:{}", self.port)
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
    })
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// The Graph tokens in the OS credential store, under their own service name.
/// There is no plaintext fallback.
#[derive(Clone)]
pub struct TokenVault {
    store: Arc<dyn CredentialStore>,
    entry: CredentialRef,
}

impl TokenVault {
    pub fn new(store: Arc<dyn CredentialStore>) -> Self {
        Self {
            store,
            entry: CredentialRef::from_persisted(TOKEN_ENTRY),
        }
    }

    /// The vault in the OS credential store.
    pub fn os() -> Self {
        Self::new(Arc::new(hane_ai::OsCredentialStore::new(TOKEN_SERVICE)))
    }

    pub fn save(&self, tokens: &StoredTokens) -> Result<(), AuthError> {
        self.store
            .set(&self.entry, &tokens.to_json())
            .map_err(|error| AuthError::Store(error.to_string()))
    }

    /// `Ok(None)` when nobody is signed in (or the entry is unreadable).
    pub fn load(&self) -> Result<Option<StoredTokens>, AuthError> {
        let stored = self
            .store
            .get(&self.entry)
            .map_err(|error| AuthError::Store(error.to_string()))?;
        Ok(stored.and_then(|text| StoredTokens::from_json(&text)))
    }

    /// Sign-out: removes the entry.
    pub fn clear(&self) -> Result<(), AuthError> {
        self.store
            .delete(&self.entry)
            .map_err(|error| AuthError::Store(error.to_string()))
    }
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
    let tokens = vault.load()?.ok_or(AuthError::NotSignedIn)?;
    if tokens.is_fresh_at(now) {
        return Ok(tokens.access_token);
    }
    let grant = refresh_tokens(http, client_id, &tokens.refresh_token)?;
    let refreshed = tokens_from_grant(grant, now, Some(&tokens.refresh_token), tokens.account)?;
    vault.save(&refreshed)?;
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
}

impl SignInAttempt {
    pub fn begin(client_id: &str) -> Result<Self, AuthError> {
        if client_id.trim().is_empty() {
            return Err(AuthError::NoClientId);
        }
        let listener =
            LoopbackListener::bind().map_err(|error| AuthError::Loopback(error.to_string()))?;
        let verifier = generate_verifier();
        let state = base64url_encode(&random_bytes(16));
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

    /// Waits for the redirect, exchanges the code, stores the tokens and
    /// returns them. Blocks; call it off the UI thread.
    pub fn complete(
        self,
        http: &dyn GraphHttp,
        vault: &TokenVault,
        timeout: Duration,
    ) -> Result<StoredTokens, AuthError> {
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
        let tokens = tokens_from_grant(grant, unix_now(), None, account)?;
        if self.cancel.load(Ordering::SeqCst) {
            return Err(AuthError::Cancelled);
        }
        vault.save(&tokens)?;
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
        let first = generate_verifier();
        let second = generate_verifier();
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
        assert!(uri.starts_with("http://127.0.0.1:"));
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
        let tokens = tokens_from_grant(grant.clone(), 1000, Some("OLD"), "A".into()).unwrap();
        assert_eq!(tokens.refresh_token, "OLD");
        assert_eq!(tokens.expires_at, 1100);
        assert_eq!(
            tokens_from_grant(grant, 1000, None, String::new()),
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
        };
        vault.save(&tokens).unwrap();
        assert_eq!(vault.load().unwrap(), Some(tokens));
        vault.clear().unwrap();
        assert_eq!(vault.load().unwrap(), None);
        // Signing out twice is not an error.
        vault.clear().unwrap();
    }

    #[test]
    fn an_unavailable_store_is_an_explicit_error() {
        let vault = TokenVault::new(Arc::new(UnavailableCredentialStore));
        let tokens = StoredTokens {
            access_token: "AT".into(),
            refresh_token: "RT".into(),
            expires_at: 1,
            account: String::new(),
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
            .split("127.0.0.1%3A")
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
