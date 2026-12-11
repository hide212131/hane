//! Share links through Microsoft Graph (Issue #815, phase 2 step 2): the
//! direct URL of phase 1 is resolved to a drive item (the shares token first,
//! the signed-in personal drive as a fallback for `d.docs.live.net` URLs whose
//! CID matches it) and `createLink` issues the link. A link whose scope is not
//! the requested one is never reported as a success.
//!
//! A failed resolution is reported; it never falls back to the direct URL.
//! Nothing here puts a token or a response body into an error text.

use crate::onedrive_graph::{
    AuthError, GraphHttp, GraphHttpReply, ShareScope, TokenVault, base64url_encode,
    percent_decode_path, sanitize_error_code, valid_access_token,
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
    /// Graph answered with a link of another scope than the requested one.
    ScopeMismatch {
        requested: ShareScope,
        actual: String,
    },
    /// A personal OneDrive cannot issue an organization link.
    OrganizationUnavailable,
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
            Self::ScopeMismatch { requested, actual } => write!(
                f,
                "設定の公開範囲 ({}) と異なる範囲 ({actual}) の既存リンクが返ったため、コピーしませんでした",
                requested.as_str()
            ),
            Self::OrganizationUnavailable => f.write_str(
                "個人用 OneDrive では「組織内」のリンクを発行できません。設定の公開範囲を「リンクを知っている全員」にしてください",
            ),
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

/// How the fallback finds the item when the shares token fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FallbackPlan {
    /// `d.docs.live.net/<CID>/...`: the signed-in user's own drive, which must
    /// be the drive of that CID.
    Personal { cid: String, item_url: String },
    /// A SharePoint URL. Finding its site and library needs
    /// `Sites.Read.All`, which Hane does not request, so there is no fallback.
    SharePointUnavailable,
    /// Any other URL.
    Unsupported,
}

/// The fallback for a direct URL.
pub(crate) fn plan_fallback(direct_url: &str) -> FallbackPlan {
    let url = direct_url.trim();
    let Some(rest) = url
        .get(..8)
        .filter(|scheme| scheme.eq_ignore_ascii_case("https://"))
        .map(|_| &url[8..])
    else {
        return FallbackPlan::Unsupported;
    };
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    // Only `%XX` is decoded: a `+` in a path is a plus, not a space.
    let segments: Vec<String> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(percent_decode_path)
        .collect();
    if segments.iter().any(|segment| segment == ".." || segment == ".") {
        return FallbackPlan::Unsupported;
    }
    if host == "d.docs.live.net" {
        return match segments.split_first() {
            Some((cid, relative)) => FallbackPlan::Personal {
                cid: cid.clone(),
                item_url: format!("{GRAPH_ROOT}/me/drive/root{}", path_suffix(relative)),
            },
            None => FallbackPlan::Unsupported,
        };
    }
    if host.ends_with(".sharepoint.com") {
        return FallbackPlan::SharePointUnavailable;
    }
    FallbackPlan::Unsupported
}

/// Whether the direct URL is of a personal OneDrive, which has no
/// organization-scoped links.
fn is_personal_url(direct_url: &str) -> bool {
    matches!(plan_fallback(direct_url), FallbackPlan::Personal { .. })
}

/// Whether `drive_id` is the personal drive of `cid` (both are hex numbers;
/// case and leading zeros do not matter).
fn drive_matches_cid(drive_id: &str, cid: &str) -> bool {
    let normalize = |text: &str| text.trim().trim_start_matches('0').to_ascii_lowercase();
    let cid = normalize(cid);
    !cid.is_empty() && normalize(drive_id) == cid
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
        FallbackPlan::Personal { cid, item_url } => {
            let item = get_item(http, token, item_url)?;
            // `/me/drive` is whoever is signed in now; the URL names a CID.
            if drive_matches_cid(&item.drive_id, cid) {
                Ok(item)
            } else {
                Err("URL のアカウントとサインイン中のアカウントのドライブが一致しません".to_owned())
            }
        }
        FallbackPlan::SharePointUnavailable => Err(
            "SharePoint の予備解決には Sites.Read.All が必要で、Hane は要求しないため使えません"
                .to_owned(),
        ),
        FallbackPlan::Unsupported => Err("この URL 形式は予備の解決に対応していません".to_owned()),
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
    let plan = plan_fallback(direct_url);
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

/// The link of a `createLink` answer (`link.webUrl`). Graph returns an
/// existing link of the same type, whatever its scope, so the answer's scope
/// must be the requested one; otherwise the link would be wider (or narrower)
/// than the setting says.
pub(crate) fn parse_create_link_response(
    status: u16,
    body: &str,
    requested: ShareScope,
) -> Result<String, ShareError> {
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
    let link = value.get("link");
    let actual = link
        .and_then(|link| link.get("scope"))
        .and_then(serde_json::Value::as_str)
        .ok_or(ShareError::BadResponse)?;
    if actual != requested.as_str() {
        return Err(ShareError::ScopeMismatch {
            requested,
            actual: sanitize_error_code(actual),
        });
    }
    link.and_then(|link| link.get("webUrl"))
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
    if scope == ShareScope::Organization && is_personal_url(direct_url) {
        return Err(ShareError::OrganizationUnavailable);
    }
    let reply = http
        .post_json(&create_link_url(&item), &token, &create_link_body(scope))
        .map_err(ShareError::Http)?;
    parse_create_link_response(reply.status, &reply.body, scope)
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
            FallbackPlan::Personal {
                cid: "ABC123".to_owned(),
                item_url: format!(
                    "{GRAPH_ROOT}/me/drive/root:/%E6%97%A5%E6%9C%AC/a%20b.md:"
                )
            }
        );
        assert_eq!(
            plan_fallback("https://d.docs.live.net/ABC123"),
            FallbackPlan::Personal {
                cid: "ABC123".to_owned(),
                item_url: format!("{GRAPH_ROOT}/me/drive/root")
            }
        );
        assert_eq!(
            plan_fallback("https://d.docs.live.net/"),
            FallbackPlan::Unsupported
        );
    }

    #[test]
    fn a_plus_in_a_url_path_stays_a_plus() {
        assert_eq!(
            plan_fallback("https://d.docs.live.net/ABC/Work+Notes/a.md"),
            FallbackPlan::Personal {
                cid: "ABC".to_owned(),
                item_url: format!("{GRAPH_ROOT}/me/drive/root:/Work%2BNotes/a.md:")
            }
        );
    }

    #[test]
    fn sharepoint_urls_have_no_fallback_without_sites_read_all() {
        assert_eq!(
            plan_fallback("https://contoso.sharepoint.com/sites/team/Shared%20Documents/a.md"),
            FallbackPlan::SharePointUnavailable
        );
    }

    #[test]
    fn unknown_url_forms_have_no_fallback() {
        assert_eq!(
            plan_fallback("https://example.com/lib/a.md"),
            FallbackPlan::Unsupported
        );
        assert_eq!(
            plan_fallback("http://d.docs.live.net/A/b.md"),
            FallbackPlan::Unsupported
        );
        assert_eq!(plan_fallback("ftp://x"), FallbackPlan::Unsupported);
        assert_eq!(
            plan_fallback("https://d.docs.live.net/A/../b.md"),
            FallbackPlan::Unsupported
        );
    }

    #[test]
    fn a_drive_matches_a_cid_by_its_hex_value() {
        assert!(drive_matches_cid("abc123", "ABC123"));
        assert!(drive_matches_cid("00abc123", "ABC123"));
        assert!(!drive_matches_cid("abc124", "ABC123"));
        assert!(!drive_matches_cid("b!DRIVE", "ABC123"));
        assert!(!drive_matches_cid("abc", ""));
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
            reply(200, r#"{"id":"ITEM1","parentReference":{"driveId":"abc"}}"#),
        );
        let item = resolve_item(&http, "AT", url).unwrap();
        assert_eq!(item.drive_id, "abc");
        assert_eq!(http.gets.lock().unwrap().len(), 2);
    }

    #[test]
    fn the_personal_fallback_refuses_another_accounts_drive() {
        let url = "https://d.docs.live.net/ABC/a.md";
        let mut http = FakeGraph::default();
        http.answers.insert(
            format!("{GRAPH_ROOT}/me/drive/root:/a.md:"),
            reply(200, ITEM),
        );
        let error = resolve_item(&http, "AT", url).unwrap_err();
        assert!(matches!(error, ShareError::Unresolved { .. }));
        assert!(error.to_string().contains("一致しません"));
    }

    #[test]
    fn a_sharepoint_url_whose_shares_lookup_failed_says_the_fallback_is_unavailable() {
        let http = FakeGraph::default();
        let error = resolve_item(
            &http,
            "AT",
            "https://contoso.sharepoint.com/sites/team/Docs/a.md",
        )
        .unwrap_err();
        assert!(error.to_string().contains("Sites.Read.All"));
        assert_eq!(http.gets.lock().unwrap().len(), 1);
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
        let organization = ShareScope::Organization;
        assert_eq!(
            parse_create_link_response(
                201,
                r#"{"id":"P","link":{"type":"view","scope":"organization","webUrl":"https://contoso-my.sharepoint.com/:t:/g/x"}}"#,
                organization,
            ),
            Ok("https://contoso-my.sharepoint.com/:t:/g/x".to_owned())
        );
        assert_eq!(
            parse_create_link_response(200, r#"{"link":{"scope":"organization"}}"#, organization),
            Err(ShareError::BadResponse)
        );
        assert_eq!(
            parse_create_link_response(
                200,
                r#"{"link":{"scope":"organization","webUrl":"javascript:x"}}"#,
                organization,
            ),
            Err(ShareError::BadResponse)
        );
        assert_eq!(
            parse_create_link_response(200, "nope", organization),
            Err(ShareError::BadResponse)
        );
    }

    #[test]
    fn an_existing_link_of_another_scope_is_not_a_success() {
        let anonymous_answer =
            r#"{"link":{"scope":"anonymous","webUrl":"https://1drv.ms/t/s!open"}}"#;
        let error = parse_create_link_response(200, anonymous_answer, ShareScope::Organization)
            .unwrap_err();
        assert_eq!(
            error,
            ShareError::ScopeMismatch {
                requested: ShareScope::Organization,
                actual: "anonymous".to_owned(),
            }
        );
        assert!(!error.to_string().contains("1drv.ms"));
        // A missing scope cannot be checked either.
        assert_eq!(
            parse_create_link_response(
                200,
                r#"{"link":{"webUrl":"https://1drv.ms/t/s!x"}}"#,
                ShareScope::Organization,
            ),
            Err(ShareError::BadResponse)
        );
        assert!(
            parse_create_link_response(200, anonymous_answer, ShareScope::Anonymous).is_ok()
        );
    }

    #[test]
    fn a_personal_drive_gets_no_organization_link_request() {
        let url = "https://d.docs.live.net/ABC/a.md";
        let mut http = FakeGraph::default();
        http.answers.insert(
            shares_item_url(url),
            reply(200, r#"{"id":"I","parentReference":{"driveId":"abc"}}"#),
        );
        let result = create_share_link(
            &http,
            &signed_in_vault(),
            "cid",
            url,
            ShareScope::Organization,
            10,
        );
        assert_eq!(result, Err(ShareError::OrganizationUnavailable));
        assert!(http.posts.lock().unwrap().is_empty());
    }

    #[test]
    fn a_refused_create_link_keeps_only_the_status_and_error_code() {
        let error = parse_create_link_response(
            403,
            r#"{"error":{"code":"accessDenied","message":"secret detail"}}"#,
            ShareScope::Organization,
        )
        .unwrap_err();
        assert_eq!(
            error,
            ShareError::CreateLink("HTTP 403: accessDenied".to_owned())
        );
        assert!(!error.to_string().contains("secret"));
        assert_eq!(
            parse_create_link_response(500, "<html>", ShareScope::Organization),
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
                client_id: "cid".to_owned(),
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
            r#"{"link":{"scope":"anonymous","webUrl":"https://1drv.ms/t/s!abc"}}"#,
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
