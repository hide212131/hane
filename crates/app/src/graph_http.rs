//! The Microsoft sign-in / Graph HTTP calls of the OneDrive link feature
//! (Issue #815), carried over the application's own HTTPS transport so the
//! proxy settings and the system trust store apply exactly as for the update
//! check. No separate HTTP stack is involved.

use std::sync::Arc;
use std::time::{Duration, Instant};

use hane_ui::{GraphHttp, GraphHttpReply};
use hane_update::download::{Request, Response};

use crate::https_transport::{LazyHttpsTransport, NetworkProvider};

const USER_AGENT: &str = "Hane";
const CONNECT_TIMEOUT_MS: u64 = 10_000;
const READ_TIMEOUT_MS: u64 = 15_000;
const DEADLINE_MS: u64 = 30_000;
/// Token and Graph answers are small JSON documents.
const MAX_BODY_BYTES: usize = 256 * 1024;

pub(crate) struct GraphHttpAdapter {
    transport: LazyHttpsTransport,
}

impl GraphHttpAdapter {
    pub(crate) fn new(network: NetworkProvider) -> Arc<Self> {
        Arc::new(Self {
            transport: LazyHttpsTransport::new(network),
        })
    }

    fn request(url: &str) -> Request {
        Request {
            url: url.to_owned(),
            accept: "application/json",
            user_agent: USER_AGENT,
            api_version: None,
            connect_timeout_ms: CONNECT_TIMEOUT_MS,
            read_timeout_ms: READ_TIMEOUT_MS,
            deadline_ms: DEADLINE_MS,
        }
    }

    fn exchange(
        &self,
        url: &str,
        method: &str,
        extra_head: &str,
        body: Option<&[u8]>,
    ) -> Result<GraphHttpReply, String> {
        let deadline = Instant::now() + Duration::from_millis(DEADLINE_MS);
        let response = self
            .transport
            .send(&Self::request(url), method, extra_head, body)
            .map_err(|error| error.detail)?;
        read_reply(response, deadline)
    }
}

/// Reads the whole body; the request's overall deadline also bounds a slow
/// trickle of small reads.
fn read_reply(response: Response, deadline: Instant) -> Result<GraphHttpReply, String> {
    let status = response.status;
    let mut reader = response.body;
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        if remaining_ms == 0 {
            return Err("the response took too long".to_owned());
        }
        let wait_ms = READ_TIMEOUT_MS.min(u64::try_from(remaining_ms).unwrap_or(u64::MAX));
        let read = reader
            .read_within(&mut buffer, wait_ms)
            .map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        if data.len() + read > MAX_BODY_BYTES {
            return Err("the response is too large".to_owned());
        }
        data.extend_from_slice(&buffer[..read]);
    }
    let body = String::from_utf8(data).map_err(|_| "the response is not UTF-8".to_owned())?;
    Ok(GraphHttpReply { status, body })
}

impl GraphHttp for GraphHttpAdapter {
    fn post_form(&self, url: &str, form: &str) -> Result<GraphHttpReply, String> {
        self.exchange(
            url,
            "POST",
            "Content-Type: application/x-www-form-urlencoded\r\n",
            Some(form.as_bytes()),
        )
    }

    fn post_json(&self, url: &str, bearer: &str, json: &str) -> Result<GraphHttpReply, String> {
        if bearer.chars().any(|c| c.is_ascii_control() || c == ' ') {
            return Err("the access token is not usable".to_owned());
        }
        self.exchange(
            url,
            "POST",
            &format!("Content-Type: application/json\r\nAuthorization: Bearer {bearer}\r\n"),
            Some(json.as_bytes()),
        )
    }

    fn get_json(&self, url: &str, bearer: &str) -> Result<GraphHttpReply, String> {
        if bearer.chars().any(|c| c.is_ascii_control() || c == ' ') {
            return Err("the access token is not usable".to_owned());
        }
        self.exchange(
            url,
            "GET",
            &format!("Authorization: Bearer {bearer}\r\n"),
            None,
        )
    }
}
