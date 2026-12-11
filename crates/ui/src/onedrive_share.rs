//! Share links through Microsoft Graph (Issue #815, phase 2 step 2): the
//! direct URL of phase 1 is resolved to a drive item (the shares token first,
//! the drive and relative path as a fallback) and `createLink` issues the
//! link.
//!
//! A failed resolution is reported; it never falls back to the direct URL.
//! Nothing here puts a token or a response body into an error text.

use crate::onedrive_graph::{
    AuthError, GraphHttp, GraphHttpReply, ShareScope, TokenVault, base64url_encode,
    percent_decode, sanitize_error_code, valid_access_token,
};
use crate::onedrive_link::percent_encode;

const GRAPH_ROOT: &str = "https://graph.microsoft.com/v1.0";

/// A drive item as Graph names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DriveItemRef {
    pub(crate) drive_id: String,
    pub(crate) item_id: String,
}

/// Why no share link was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShareError {
    Auth(AuthError),
    /// Neither resolution path found the item.
    Unresolved { shares: String, fallback: String },
    /// `createLink` was refused.
    CreateLink(String),
    BadResponse,
    Http(String),
}

impl std::fmt::Display for ShareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(error) => write!(f, "{error}"),
            Self::Unresolved { shares, fallback } => write!(
                f,
                "OneDrive/SharePoint 上のアイテムを特定できませんでした (shares: {shares} / 予備: {fallback})"
            ),
            Self::CreateLink(reason) => write!(f, "共有リンクを発行できませんでした ({reason})"),
            Self::BadResponse => f.write_str("共有リンクの応答を解釈できませんでした"),
            Self::Http(reason) => write!(f, "通信に失敗しました: {reason}"),
        }
    }
}

impl From<AuthError> for ShareError {
    fn from(error: AuthError) -> Self {
        Self::Auth(error)
    }
}

fn is_success(reply: &GraphHttpReply) -> bool {
    (200..300).contains(&reply.status)
}

// ---------------------------------------------------------------------------
// Item resolution
// ---------------------------------------------------------------------------

/// The `u!` sharing token of a URL: base64url without padding.
pub(crate) fn share_token(url: &str) -> String {
    format!("u!{}", base64url_encode(url.as_bytes()))
}

pub(crate) fn shares_item_url(direct_url: &str) -> String {
    format!("{GRAPH_ROOT}/shares/{}/driveItem", share_token(direct_url))
}

/// Reads `id` and `parentReference.driveId` of a driveItem.
pub(crate) fn parse_drive_item(body: &str) -> Option<DriveItemRef> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let item_id = value.get("id")?.as_str()?.trim();
    let drive_id = value
        .get("parentReference")?
        .get("driveId")?
        .as_str()?
        .trim();
    (!item_id.is_empty() && !drive_id.is_empty()).then(|| DriveItemRef {
        drive_id: drive_id.to_owned(),
        item_id: item_id.to_owned(),
    })
}

/// A URL in which only the characters of Graph identifiers (which include
/// commas in site IDs) stay literal.
fn id_segment(id: &str) -> String {
    percent_encode(id).replace("%2C", ",")
}

/// `:/a/b:` for a relative path, nothing for the drive root.
fn path_suffix(segments: &[String]) -> String {
    if segments.is_empty() {
        String::new()
    } else {
        let joined = segments
            .iter()
            .map(|segment| percent_encode(segment))
            .collect::<Vec<_>>()
            .join("/");
        format!(":/{joined}:")
    }
}

/// How the fallback finds the item from a known direct URL form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FallbackPlan {
    /// `d.docs.live.net/<CID>/...`: the signed-in user's own drive.
    Personal { item_url: String },
    /// A SharePoint DavUrl: the site, then the library, then the path.
    SharePoint {
        host: String,
        site_path: Vec<String>,
        library: String,
        rest: Vec<String>,
    },
}

/// The fallback for the two known URL forms; `None` for any other URL.
pub(crate) fn plan_fallback(direct_url: &str) -> Option<FallbackPlan> {
    let url = direct_url.trim();
    let rest = url
        .get(..8)
        .filter(|scheme| scheme.eq_ignore_ascii_case("https://"))
        .map(|_| &url[8..])?;
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    let segments: Vec<String> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(percent_decode)
        .collect();
    if segments.iter().any(|segment| segment == ".." || segment == ".") {
        return None;
    }
    if host == "d.docs.live.net" {
        let (_cid, relative) = segments.split_first()?;
        return Some(FallbackPlan::Personal {
            item_url: format!("{GRAPH_ROOT}/me/drive/root{}", path_suffix(relative)),
        });
    }
    if host.ends_with(".sharepoint.com") {
        let first = segments.first()?;
        let managed = ["sites", "teams", "personal"]
            .iter()
            .any(|prefix| first.eq_ignore_ascii_case(prefix));
        let site_length = if managed { 2 } else { 0 };
        if segments.len() < site_length + 1 {
            return None;
        }
        return Some(FallbackPlan::SharePoint {
            host,
            site_path: segments[..site_length].to_vec(),
            library: segments[site_length].clone(),
            rest: segments[site_length + 1..].to_vec(),
        });
    }
    None
}

fn comparable_url(url: &str) -> String {
    percent_decode(url).trim_end_matches('/').to_lowercase()
}

/// The ID of the drive whose web URL is `library_url`, from a `drives` list.
pub(crate) fn find_library_drive(body: &str, library_url: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let wanted = comparable_url(library_url);
    value
        .get("value")?
        .as_array()?
        .iter()
        .find(|drive| {
            drive
                .get("webUrl")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|web_url| comparable_url(web_url) == wanted)
        })?
        .get("id")?
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn get_ok(http: &dyn GraphHttp, token: &str, url: &str) -> Result<String, String> {
    let reply = http
        .get_json(url, token)
        .map_err(|error| format!("通信に失敗 ({error})"))?;
    if is_success(&reply) {
        Ok(reply.body)
    } else {
        Err(format!("HTTP {}", reply.status))
    }
}

fn get_item(http: &dyn GraphHttp, token: &str, url: &str) -> Result<DriveItemRef, String> {
    let body = get_ok(http, token, url)?;
    parse_drive_item(&body).ok_or_else(|| "応答を解釈できません".to_owned())
}

fn resolve_with_plan(
    http: &dyn GraphHttp,
    token: &str,
    plan: &FallbackPlan,
) -> Result<DriveItemRef, String> {
    match plan {
        FallbackPlan::Personal { item_url } => get_item(http, token, item_url),
        FallbackPlan::SharePoint {
            host,
            site_path,
            library,
            rest,
        } => {
            let site_url = if site_path.is_empty() {
                format!("{GRAPH_ROOT}/sites/{host}")
            } else {
                let site_path = site_path
                    .iter()
                    .map(|segment| percent_encode(segment))
                    .collect::<Vec<_>>()
                    .join("/");
                format!("{GRAPH_ROOT}/sites/{host}:/{site_path}")
            };
            let site_body = get_ok(http, token, &site_url)?;
            let site_id = serde_json::from_str::<serde_json::Value>(&site_body)
                .ok()
                .and_then(|value| value.get("id")?.as_str().map(str::to_owned))
                .filter(|id| !id.is_empty())
                .ok_or_else(|| "サイトの応答を解釈できません".to_owned())?;
            let drives_url = format!(
                "{GRAPH_ROOT}/sites/{}/drives?$select=id,webUrl",
                id_segment(&site_id)
            );
            let drives_body = get_ok(http, token, &drives_url)?;
            let mut library_url = format!("https://{host}");
            for segment in site_path.iter().chain(std::iter::once(library)) {
                library_url.push('/');
                library_url.push_str(&percent_encode(segment));
            }
            let drive_id = find_library_drive(&drives_body, &library_url)
                .ok_or_else(|| "ドキュメントライブラリを特定できません".to_owned())?;
            let item_url = format!(
                "{GRAPH_ROOT}/drives/{}/root{}",
                id_segment(&drive_id),
                path_suffix(rest)
            );
            get_item(http, token, &item_url)
        }
    }
}

/// Resolves the direct URL to a drive item: the shares token first, and only
/// when that fails the drive and relative path of a known URL form.
pub(crate) fn resolve_item(
    http: &dyn GraphHttp,
    token: &str,
    direct_url: &str,
) -> Result<DriveItemRef, ShareError> {
    let shares = match get_item(http, token, &shares_item_url(direct_url)) {
        Ok(item) => return Ok(item),
        Err(reason) => reason,
    };
    let Some(plan) = plan_fallback(direct_url) else {
        return Err(ShareError::Unresolved {
            shares,
            fallback: "この URL 形式は予備の解決に対応していません".to_owned(),
        });
    };
    resolve_with_plan(http, token, &plan).map_err(|fallback| ShareError::Unresolved {
        shares,
        fallback,
    })
}

// ---------------------------------------------------------------------------
// createLink
// ---------------------------------------------------------------------------

pub(crate) fn create_link_url(item: &DriveItemRef) -> String {
    format!(
        "{GRAPH_ROOT}/drives/{}/items/{}/createLink",
        id_segment(&item.drive_id),
        id_segment(&item.item_id)
    )
}

/// The request body: a view link of the configured scope.
pub(crate) fn create_link_body(scope: ShareScope) -> String {
    serde_json::json!({ "type": "view", "scope": scope.as_str() }).to_string()
}

/// The link of a `createLink` answer (`link.webUrl`).
pub(crate) fn parse_create_link_response(status: u16, body: &str) -> Result<String, ShareError> {
    if !(200..300).contains(&status) {
        let code = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|value| {
                value
                    .get("error")?
                    .get("code")?
                    .as_str()
                    .map(sanitize_error_code)
            });
        return Err(ShareError::CreateLink(match code {
            Some(code) => format!("HTTP {status}: {code}"),
            None => format!("HTTP {status}"),
        }));
    }
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| ShareError::BadResponse)?;
    value
        .get("link")
        .and_then(|link| link.get("webUrl"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|url| url.to_ascii_lowercase().starts_with("https://"))
        .map(str::to_owned)
        .ok_or(ShareError::BadResponse)
}

/// Resolves `direct_url` and issues a view link for it. Blocks; call it off
/// the UI thread.
pub(crate) fn create_share_link(
    http: &dyn GraphHttp,
    vault: &TokenVault,
    client_id: &str,
    direct_url: &str,
    scope: ShareScope,
    now: u64,
) -> Result<String, ShareError> {
    let token = valid_access_token(http, vault, client_id, now)?;
    let item = resolve_item(http, &token, direct_url)?;
    let reply = http
        .post_json(&create_link_url(&item), &token, &create_link_body(scope))
        .map_err(ShareError::Http)?;
    parse_create_link_response(reply.status, &reply.body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onedrive_graph::StoredTokens;
    use hane_ai::FakeCredentialStore;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeGraph {
        gets: Mutex<Vec<String>>,
        posts: Mutex<Vec<(String, String)>>,
        answers: HashMap<String, GraphHttpReply>,
        post_answer: Option<GraphHttpReply>,
    }

    fn reply(status: u16, body: &str) -> GraphHttpReply {
        GraphHttpReply {
            status,
            body: body.to_owned(),
        }
    }

    impl GraphHttp for FakeGraph {
        fn post_form(&self, _url: &str, _form: &str) -> Result<GraphHttpReply, String> {
            Err("unused".to_owned())
        }

        fn get_json(&self, url: &str, _bearer: &str) -> Result<GraphHttpReply, String> {
            self.gets.lock().unwrap().push(url.to_owned());
            Ok(self
                .answers
                .get(url)
                .cloned()
                .unwrap_or_else(|| reply(404, "{}")))
        }

        fn post_json(
            &self,
            url: &str,
            _bearer: &str,
            json: &str,
        ) -> Result<GraphHttpReply, String> {
            self.posts
                .lock()
                .unwrap()
                .push((url.to_owned(), json.to_owned()));
            self.post_answer.clone().ok_or_else(|| "offline".to_owned())
        }
    }

    const ITEM: &str = r#"{"id":"ITEM1","parentReference":{"driveId":"b!DRIVE"}}"#;

    #[test]
    fn the_share_token_is_u_bang_base64url_without_padding() {
        assert_eq!(share_token("a"), "u!YQ");
        assert_eq!(share_token("fo"), "u!Zm8");
        assert_eq!(share_token("foo"), "u!Zm9v");
        assert!(!share_token("https://x/日本語?a=b~c").contains(['=', '+', '/']));
    }

    #[test]
    fn drive_items_are_read_from_the_answer() {
        assert_eq!(
            parse_drive_item(ITEM),
            Some(DriveItemRef {
                drive_id: "b!DRIVE".to_owned(),
                item_id: "ITEM1".to_owned()
            })
        );
        assert_eq!(parse_drive_item(r#"{"id":"I"}"#), None);
        assert_eq!(parse_drive_item(r#"{"id":"","parentReference":{"driveId":"D"}}"#), None);
        assert_eq!(parse_drive_item("nope"), None);
    }

    #[test]
    fn personal_urls_resolve_through_the_signed_in_drive() {
        assert_eq!(
            plan_fallback("https://d.docs.live.net/ABC123/%E6%97%A5%E6%9C%AC/a%20b.md"),
            Some(FallbackPlan::Personal {
                item_url: format!(
                    "{GRAPH_ROOT}/me/drive/root:/%E6%97%A5%E6%9C%AC/a%20b.md:"
                )
            })
        );
        assert_eq!(
            plan_fallback("https://d.docs.live.net/ABC123"),
            Some(FallbackPlan::Personal {
                item_url: format!("{GRAPH_ROOT}/me/drive/root")
            })
        );
        assert_eq!(plan_fallback("https://d.docs.live.net/"), None);
    }

    #[test]
    fn sharepoint_urls_split_into_site_library_and_path() {
        assert_eq!(
            plan_fallback("https://contoso.sharepoint.com/sites/team/Shared%20Documents/メモ/a.md"),
            Some(FallbackPlan::SharePoint {
                host: "contoso.sharepoint.com".to_owned(),
                site_path: vec!["sites".to_owned(), "team".to_owned()],
                library: "Shared Documents".to_owned(),
                rest: vec!["メモ".to_owned(), "a.md".to_owned()],
            })
        );
        assert_eq!(
            plan_fallback("https://contoso.sharepoint.com/Docs/a.md"),
            Some(FallbackPlan::SharePoint {
                host: "contoso.sharepoint.com".to_owned(),
                site_path: Vec::new(),
                library: "Docs".to_owned(),
                rest: vec!["a.md".to_owned()],
            })
        );
        assert_eq!(plan_fallback("https://contoso.sharepoint.com/sites/team"), None);
    }

    #[test]
    fn unknown_url_forms_have_no_fallback() {
        assert_eq!(plan_fallback("https://example.com/lib/a.md"), None);
        assert_eq!(plan_fallback("http://d.docs.live.net/A/b.md"), None);
        assert_eq!(plan_fallback("ftp://x"), None);
        assert_eq!(plan_fallback("https://d.docs.live.net/A/../b.md"), None);
    }

    #[test]
    fn the_library_drive_is_matched_by_its_web_url() {
        let drives = r#"{"value":[
            {"id":"d1","webUrl":"https://contoso.sharepoint.com/sites/team/Lists"},
            {"id":"d2","webUrl":"https://contoso.sharepoint.com/sites/team/Shared%20Documents"}]}"#;
        assert_eq!(
            find_library_drive(
                drives,
                "https://contoso.sharepoint.com/sites/team/Shared%20Documents"
            ),
            Some("d2".to_owned())
        );
        assert_eq!(
            find_library_drive(drives, "https://contoso.sharepoint.com/sites/team/Other"),
            None
        );
    }

    #[test]
    fn the_shares_token_is_tried_first_and_the_fallback_is_not_used_on_success() {
        let url = "https://d.docs.live.net/ABC/a.md";
        let mut http = FakeGraph::default();
        http.answers
            .insert(shares_item_url(url), reply(200, ITEM));
        let item = resolve_item(&http, "AT", url).unwrap();
        assert_eq!(item.item_id, "ITEM1");
        assert_eq!(*http.gets.lock().unwrap(), vec![shares_item_url(url)]);
    }

    #[test]
    fn a_failed_shares_lookup_falls_back_to_the_personal_drive() {
        let url = "https://d.docs.live.net/ABC/a.md";
        let mut http = FakeGraph::default();
        http.answers.insert(
            format!("{GRAPH_ROOT}/me/drive/root:/a.md:"),
            reply(200, ITEM),
        );
        let item = resolve_item(&http, "AT", url).unwrap();
        assert_eq!(item.drive_id, "b!DRIVE");
        assert_eq!(http.gets.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_failed_shares_lookup_falls_back_to_the_sharepoint_library() {
        let url = "https://contoso.sharepoint.com/sites/team/Docs/a.md";
        let mut http = FakeGraph::default();
        http.answers.insert(
            format!("{GRAPH_ROOT}/sites/contoso.sharepoint.com:/sites/team"),
            reply(200, r#"{"id":"contoso.sharepoint.com,g1,g2"}"#),
        );
        http.answers.insert(
            format!("{GRAPH_ROOT}/sites/contoso.sharepoint.com,g1,g2/drives?$select=id,webUrl"),
            reply(
                200,
                r#"{"value":[{"id":"b!LIB","webUrl":"https://contoso.sharepoint.com/sites/team/Docs"}]}"#,
            ),
        );
        http.answers.insert(
            format!("{GRAPH_ROOT}/drives/b%21LIB/root:/a.md:"),
            reply(200, ITEM),
        );
        let item = resolve_item(&http, "AT", url).unwrap();
        assert_eq!(item.item_id, "ITEM1");
    }

    #[test]
    fn when_both_paths_fail_the_error_says_so_and_names_no_direct_url_fallback() {
        let http = FakeGraph::default();
        let error = resolve_item(&http, "AT", "https://d.docs.live.net/ABC/a.md").unwrap_err();
        assert!(matches!(error, ShareError::Unresolved { .. }));
        let text = error.to_string();
        assert!(text.contains("shares: HTTP 404"));
        assert!(text.contains("予備: HTTP 404"));

        let manual = resolve_item(&http, "AT", "https://example.com/lib/a.md").unwrap_err();
        assert!(manual.to_string().contains("対応していません"));
    }

    #[test]
    fn the_create_link_request_is_a_view_link_of_the_configured_scope() {
        let item = DriveItemRef {
            drive_id: "b!DRIVE".to_owned(),
            item_id: "ITEM1".to_owned(),
        };
        assert_eq!(
            create_link_url(&item),
            format!("{GRAPH_ROOT}/drives/b%21DRIVE/items/ITEM1/createLink")
        );
        let organization: serde_json::Value =
            serde_json::from_str(&create_link_body(ShareScope::Organization)).unwrap();
        assert_eq!(
            organization,
            serde_json::json!({"type": "view", "scope": "organization"})
        );
        let anonymous: serde_json::Value =
            serde_json::from_str(&create_link_body(ShareScope::Anonymous)).unwrap();
        assert_eq!(
            anonymous,
            serde_json::json!({"type": "view", "scope": "anonymous"})
        );
    }

    #[test]
    fn the_create_link_answer_yields_the_web_url() {
        assert_eq!(
            parse_create_link_response(
                201,
                r#"{"id":"P","link":{"type":"view","scope":"organization","webUrl":"https://contoso-my.sharepoint.com/:t:/g/x"}}"#
            ),
            Ok("https://contoso-my.sharepoint.com/:t:/g/x".to_owned())
        );
        assert_eq!(
            parse_create_link_response(200, r#"{"link":{}}"#),
            Err(ShareError::BadResponse)
        );
        assert_eq!(
            parse_create_link_response(200, r#"{"link":{"webUrl":"javascript:x"}}"#),
            Err(ShareError::BadResponse)
        );
        assert_eq!(
            parse_create_link_response(200, "nope"),
            Err(ShareError::BadResponse)
        );
    }

    #[test]
    fn a_refused_create_link_keeps_only_the_status_and_error_code() {
        let error = parse_create_link_response(
            403,
            r#"{"error":{"code":"accessDenied","message":"secret detail"}}"#,
        )
        .unwrap_err();
        assert_eq!(
            error,
            ShareError::CreateLink("HTTP 403: accessDenied".to_owned())
        );
        assert!(!error.to_string().contains("secret"));
        assert_eq!(
            parse_create_link_response(500, "<html>"),
            Err(ShareError::CreateLink("HTTP 500".to_owned()))
        );
    }

    fn signed_in_vault() -> TokenVault {
        let vault = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        vault
            .save(&StoredTokens {
                access_token: "AT".to_owned(),
                refresh_token: "RT".to_owned(),
                expires_at: 1_000_000,
                account: "A".to_owned(),
            })
            .unwrap();
        vault
    }

    #[test]
    fn issuing_a_link_resolves_then_posts_create_link() {
        let url = "https://d.docs.live.net/ABC/a.md";
        let mut http = FakeGraph::default();
        http.answers
            .insert(shares_item_url(url), reply(200, ITEM));
        http.post_answer = Some(reply(
            201,
            r#"{"link":{"webUrl":"https://1drv.ms/t/s!abc"}}"#,
        ));
        let link = create_share_link(
            &http,
            &signed_in_vault(),
            "cid",
            url,
            ShareScope::Anonymous,
            10,
        )
        .unwrap();
        assert_eq!(link, "https://1drv.ms/t/s!abc");
        let posts = http.posts.lock().unwrap();
        assert!(posts[0].0.ends_with("/drives/b%21DRIVE/items/ITEM1/createLink"));
        assert!(posts[0].1.contains("\"anonymous\""));
    }

    #[test]
    fn issuing_without_a_sign_in_or_without_an_item_creates_no_link() {
        let url = "https://d.docs.live.net/ABC/a.md";
        let http = FakeGraph::default();
        let signed_out = TokenVault::new(Arc::new(FakeCredentialStore::new()));
        assert_eq!(
            create_share_link(&http, &signed_out, "cid", url, ShareScope::default(), 10),
            Err(ShareError::Auth(AuthError::NotSignedIn))
        );
        let unresolved = create_share_link(
            &http,
            &signed_in_vault(),
            "cid",
            url,
            ShareScope::default(),
            10,
        );
        assert!(matches!(unresolved, Err(ShareError::Unresolved { .. })));
        assert!(http.posts.lock().unwrap().is_empty());
    }
}
