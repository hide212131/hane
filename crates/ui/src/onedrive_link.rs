//! OneDrive / SharePoint direct links for files under a synced folder
//! (Issue #815, phase 1). No authentication is involved: a link is the web
//! root of the synced library plus the path relative to its local mount.

use std::path::{Path, PathBuf};

/// One synced library: where it is mounted locally and its web root URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkMapping {
    pub(crate) local_root: PathBuf,
    pub(crate) url_root: String,
}

/// Builds the direct URL for `path`, or `None` when no mapping contains it.
/// When several mappings contain the path the longest local root wins; among
/// equal lengths the earlier mapping wins, so callers list hand-registered
/// mappings first.
pub(crate) fn resolve_link(path: &Path, mappings: &[LinkMapping]) -> Option<String> {
    resolve_link_with(&path.to_string_lossy(), mappings, cfg!(windows))
}

/// Resolution against the manual mappings first, then the automatically
/// detected ones.
pub(crate) fn resolve_link_for_settings(path: &Path, manual_json: &str) -> Option<String> {
    let mut mappings = parse_manual_mappings(manual_json);
    mappings.extend(cached_auto_mappings());
    resolve_link(path, &mappings)
}

/// How long a detection result is reused. Menus resolve on every render while
/// open, so the sync client's files are not re-read each frame.
const AUTO_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

type AutoCache = Option<(std::time::Instant, Vec<LinkMapping>)>;

/// `auto_mappings` with a short-lived cache. Only the automatic result is
/// cached; hand-registered mappings are always read from the current settings.
fn cached_auto_mappings() -> Vec<LinkMapping> {
    static CACHE: std::sync::Mutex<AutoCache> = std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((at, mappings)) = cache.as_ref() {
        if at.elapsed() < AUTO_CACHE_TTL {
            return mappings.clone();
        }
    }
    let mappings = auto_mappings();
    *cache = Some((std::time::Instant::now(), mappings.clone()));
    mappings
}

fn split_segments(text: &str, windows: bool) -> Vec<&str> {
    text.split(|c| c == '/' || (windows && c == '\\'))
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn same_segment(a: &str, b: &str, windows: bool) -> bool {
    if windows {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

fn resolve_link_with(path: &str, mappings: &[LinkMapping], windows: bool) -> Option<String> {
    let path_segments = split_segments(path, windows);
    // An unresolved `..` could escape the root, so it never matches.
    if path_segments.contains(&"..") {
        return None;
    }
    let mut best: Option<(usize, &LinkMapping)> = None;
    for mapping in mappings {
        let root = mapping.local_root.to_string_lossy();
        let root_segments = split_segments(&root, windows);
        if root_segments.is_empty()
            || root_segments.contains(&"..")
            || mapping.url_root.trim().is_empty()
        {
            continue;
        }
        if root_segments.len() > path_segments.len() {
            continue;
        }
        let contained = root_segments
            .iter()
            .zip(&path_segments)
            .all(|(root, segment)| same_segment(root, segment, windows));
        if contained && best.is_none_or(|(length, _)| root_segments.len() > length) {
            best = Some((root_segments.len(), mapping));
        }
    }
    let (length, mapping) = best?;
    let relative = &path_segments[length..];
    let url_root = mapping.url_root.trim();
    if relative.is_empty() {
        return Some(url_root.to_owned());
    }
    let mut url = url_root.trim_end_matches('/').to_owned();
    for segment in relative {
        url.push('/');
        url.push_str(&percent_encode(segment));
    }
    Some(url)
}

/// Percent-encodes everything except the RFC 3986 unreserved characters.
fn percent_encode(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Reads the `onedrive_link_mappings` setting: a JSON array of
/// `{"local": "...", "url": "..."}`. Broken JSON, or entries without both
/// strings, yield nothing.
pub(crate) fn parse_manual_mappings(json: &str) -> Vec<LinkMapping> {
    let Ok(serde_json::Value::Array(entries)) = serde_json::from_str::<serde_json::Value>(json)
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let local = entry.get("local")?.as_str()?.trim();
            let url = entry.get("url")?.as_str()?.trim();
            (!local.is_empty() && !url.is_empty()).then(|| LinkMapping {
                local_root: PathBuf::from(local),
                url_root: url.to_owned(),
            })
        })
        .collect()
}

/// Mappings found from the OneDrive sync client's settings. Windows only; any
/// other platform, or an unreadable / missing client, gives an empty list.
#[cfg(windows)]
pub(crate) fn auto_mappings() -> Vec<LinkMapping> {
    let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") else {
        return Vec::new();
    };
    let settings = PathBuf::from(local_app_data)
        .join("Microsoft")
        .join("OneDrive")
        .join("settings");
    let Ok(folders) = std::fs::read_dir(settings) else {
        return Vec::new();
    };
    let mut mappings: Vec<LinkMapping> = Vec::new();
    for folder in folders.flatten() {
        let name = folder.file_name().to_string_lossy().to_lowercase();
        if !(name == "personal" || name.starts_with("business")) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(folder.path()) else {
            continue;
        };
        for file in files.flatten() {
            let is_ini = file
                .path()
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("ini"));
            if !is_ini {
                continue;
            }
            let Ok(bytes) = std::fs::read(file.path()) else {
                continue;
            };
            for mapping in mappings_from_ini(&decode_ini(&bytes)) {
                if !mappings.contains(&mapping) {
                    mappings.push(mapping);
                }
            }
        }
    }
    mappings
}

#[cfg(not(windows))]
pub(crate) fn auto_mappings() -> Vec<LinkMapping> {
    Vec::new()
}

/// The sync client writes UTF-16LE with a BOM in some versions and plain
/// UTF-8 in others.
#[cfg(any(windows, test))]
fn decode_ini(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (pairs, _) = rest.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        return String::from_utf16_lossy(&units);
    }
    let text = String::from_utf8_lossy(bytes);
    text.trim_start_matches('\u{feff}').to_owned()
}

/// Builds mappings from one sync-client `.ini`. Tolerant by design: it looks
/// for local mount paths in `libraryScope` lines and for web roots in
/// `DavUrlNamespace` values or `https://d.docs.live.net/<CID>` URLs, and pairs
/// them only when the file offers exactly one of each (so it never guesses
/// between several candidates; several of either gives an empty list).
#[cfg(any(windows, test))]
fn mappings_from_ini(contents: &str) -> Vec<LinkMapping> {
    let mut locals: Vec<String> = Vec::new();
    let mut urls: Vec<String> = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_lowercase();
        if key == "libraryscope" {
            for (index, part) in value.split('"').enumerate() {
                if index % 2 == 1 && looks_like_local_path(part) {
                    push_unique(&mut locals, part.trim().to_owned());
                }
            }
        } else if key == "davurlnamespace" {
            let url = value.trim().trim_matches('"').trim();
            if url.to_lowercase().starts_with("https://") {
                push_unique_url(&mut urls, url.to_owned());
            }
        }
        for url in personal_urls(value) {
            push_unique_url(&mut urls, url);
        }
    }
    if locals.len() != 1 || urls.len() != 1 {
        return Vec::new();
    }
    locals
        .into_iter()
        .zip(urls)
        .map(|(local, url)| LinkMapping {
            local_root: PathBuf::from(local),
            url_root: url,
        })
        .collect()
}

#[cfg(any(windows, test))]
fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// Like `push_unique`, but URLs differing only by a trailing `/` are the same.
#[cfg(any(windows, test))]
fn push_unique_url(list: &mut Vec<String>, value: String) {
    let normalized = value.trim_end_matches('/');
    if !list
        .iter()
        .any(|existing| existing.trim_end_matches('/') == normalized)
    {
        list.push(value);
    }
}

#[cfg(any(windows, test))]
fn looks_like_local_path(text: &str) -> bool {
    let text = text.trim();
    let bytes = text.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    drive || text.starts_with("\\\\")
}

/// `https://d.docs.live.net/<CID>` roots (no further path) found in a value.
#[cfg(any(windows, test))]
fn personal_urls(value: &str) -> Vec<String> {
    const PREFIX: &str = "https://d.docs.live.net/";
    // ASCII-only so byte offsets in `lower` stay valid for `value`.
    let lower = value.to_ascii_lowercase();
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = lower[from..].find(PREFIX) {
        let start = from + offset;
        let rest = &value[start + PREFIX.len()..];
        let cid_length = rest
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(rest.len());
        if cid_length > 0 {
            found.push(format!("{PREFIX}{}", &rest[..cid_length]));
        }
        from = start + PREFIX.len() + cid_length;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(local: &str, url: &str) -> LinkMapping {
        LinkMapping {
            local_root: PathBuf::from(local),
            url_root: url.to_owned(),
        }
    }

    fn resolve(path: &str, mappings: &[LinkMapping], windows: bool) -> Option<String> {
        resolve_link_with(path, mappings, windows)
    }

    #[test]
    fn japanese_file_names_are_percent_encoded() {
        let mappings = [mapping("/sync/OneDrive", "https://d.docs.live.net/ABC123")];
        assert_eq!(
            resolve("/sync/OneDrive/日本語 ノート.md", &mappings, false).as_deref(),
            Some("https://d.docs.live.net/ABC123/%E6%97%A5%E6%9C%AC%E8%AA%9E%20%E3%83%8E%E3%83%BC%E3%83%88.md")
        );
    }

    #[test]
    fn spaces_and_nested_folders_become_separate_segments() {
        let mappings = [mapping("/sync/OneDrive", "https://example.com/lib")];
        assert_eq!(
            resolve("/sync/OneDrive/My Docs/sub dir/a b.md", &mappings, false).as_deref(),
            Some("https://example.com/lib/My%20Docs/sub%20dir/a%20b.md")
        );
    }

    #[test]
    fn unreserved_characters_are_kept() {
        let mappings = [mapping("/r", "https://example.com")];
        assert_eq!(
            resolve("/r/a-b_c.d~e.md", &mappings, false).as_deref(),
            Some("https://example.com/a-b_c.d~e.md")
        );
    }

    #[test]
    fn longest_root_wins() {
        let mappings = [
            mapping("/sync", "https://example.com/outer"),
            mapping("/sync/team", "https://example.com/inner"),
        ];
        assert_eq!(
            resolve("/sync/team/x.md", &mappings, false).as_deref(),
            Some("https://example.com/inner/x.md")
        );
        assert_eq!(
            resolve("/sync/other/x.md", &mappings, false).as_deref(),
            Some("https://example.com/outer/other/x.md")
        );
    }

    #[test]
    fn equal_roots_prefer_the_earlier_mapping() {
        let mappings = [
            mapping("/sync", "https://example.com/manual"),
            mapping("/sync", "https://example.com/auto"),
        ];
        assert_eq!(
            resolve("/sync/x.md", &mappings, false).as_deref(),
            Some("https://example.com/manual/x.md")
        );
    }

    #[test]
    fn no_match_is_none() {
        let mappings = [mapping("/sync", "https://example.com")];
        assert_eq!(resolve("/elsewhere/x.md", &mappings, false), None);
        assert_eq!(resolve("/syncing/x.md", &mappings, false), None);
        assert_eq!(resolve("/x.md", &[], false), None);
    }

    #[test]
    fn root_itself_returns_the_url_root() {
        let mappings = [mapping("/sync", "https://example.com/lib")];
        assert_eq!(
            resolve("/sync", &mappings, false).as_deref(),
            Some("https://example.com/lib")
        );
        assert_eq!(
            resolve("/sync/", &mappings, false).as_deref(),
            Some("https://example.com/lib")
        );
    }

    #[test]
    fn url_root_trailing_slash_does_not_matter() {
        for url in ["https://example.com/lib", "https://example.com/lib/"] {
            let mappings = [mapping("/sync", url)];
            assert_eq!(
                resolve("/sync/a.md", &mappings, false).as_deref(),
                Some("https://example.com/lib/a.md")
            );
        }
    }

    #[test]
    fn windows_paths_ignore_case_and_separator_style() {
        let mappings = [mapping(
            "C:\\Users\\Me\\OneDrive - Contoso",
            "https://contoso.sharepoint.com/sites/s/Docs/",
        )];
        assert_eq!(
            resolve("c:\\users\\me\\onedrive - contoso\\メモ\\a.md", &mappings, true).as_deref(),
            Some("https://contoso.sharepoint.com/sites/s/Docs/%E3%83%A1%E3%83%A2/a.md")
        );
        assert_eq!(
            resolve("C:/Users/Me/OneDrive - Contoso/a.md", &mappings, true).as_deref(),
            Some("https://contoso.sharepoint.com/sites/s/Docs/a.md")
        );
        assert_eq!(
            resolve("c:\\users\\me\\onedrive - contoso\\a.md", &mappings, false),
            None,
            "case-sensitive off Windows"
        );
    }

    #[test]
    fn manual_mappings_parse_valid_json() {
        let parsed = parse_manual_mappings(
            r#"[{"local":"C:\\Sync","url":"https://x/y"},{"local":"","url":"https://z"},{"local":"/a"}]"#,
        );
        assert_eq!(parsed, vec![mapping("C:\\Sync", "https://x/y")]);
    }

    #[test]
    fn manual_mappings_tolerate_broken_or_missing_json() {
        assert!(parse_manual_mappings("[{\"local\":").is_empty());
        assert!(parse_manual_mappings("{\"local\":\"a\",\"url\":\"b\"}").is_empty());
        assert!(parse_manual_mappings("").is_empty());
    }

    #[test]
    fn personal_ini_gives_a_docs_live_net_mapping() {
        let ini = "\u{feff}[Personal]\n\
            libraryScope = 0 0 \"C:\\Users\\Me\\OneDrive\" 1 2 3\n\
            url = https://d.docs.live.net/0123456789ABCDEF\n";
        assert_eq!(
            mappings_from_ini(ini),
            vec![mapping(
                "C:\\Users\\Me\\OneDrive",
                "https://d.docs.live.net/0123456789ABCDEF"
            )]
        );
    }

    #[test]
    fn sharepoint_ini_gives_a_dav_url_namespace_mapping() {
        let ini = "libraryScope = 9 \"{GUID}\" \"C:\\Users\\Me\\Contoso\\Site - Docs\" 1\n\
            DavUrlNamespace = https://contoso.sharepoint.com/sites/site/Docs/\n";
        assert_eq!(
            mappings_from_ini(ini),
            vec![mapping(
                "C:\\Users\\Me\\Contoso\\Site - Docs",
                "https://contoso.sharepoint.com/sites/site/Docs/"
            )]
        );
    }

    #[test]
    fn broken_or_ambiguous_ini_gives_nothing() {
        assert!(mappings_from_ini("").is_empty());
        assert!(mappings_from_ini("garbage\n=\n[x]").is_empty());
        assert!(mappings_from_ini("libraryScope = \"C:\\a\"\n").is_empty());
        assert!(mappings_from_ini("DavUrlNamespace = https://x.sharepoint.com/a\n").is_empty());
        assert!(mappings_from_ini(
            "libraryScope = \"C:\\a\" \"C:\\b\"\nDavUrlNamespace = https://x.sharepoint.com/a\n"
        )
        .is_empty());
    }

    #[test]
    fn unresolved_parent_segments_never_match() {
        let mappings = [mapping("/sync", "https://example.com/lib")];
        assert_eq!(resolve("/sync/../etc/x.md", &mappings, false), None);
        assert_eq!(resolve("/sync/a/../x.md", &mappings, false), None);
        let escaping = [mapping("/sync/..", "https://example.com/lib")];
        assert_eq!(resolve("/sync/../x.md", &escaping, false), None);
    }

    #[test]
    fn urls_differing_by_trailing_slash_are_one_candidate() {
        let ini = "libraryScope = \"C:\\a\"\n\
            DavUrlNamespace = https://x.sharepoint.com/a/\n\
            other = https://x.sharepoint.com/a\n\
            DavUrlNamespace = https://x.sharepoint.com/a\n";
        assert_eq!(
            mappings_from_ini(ini),
            vec![mapping("C:\\a", "https://x.sharepoint.com/a/")]
        );
    }

    #[test]
    fn several_candidates_on_both_sides_give_nothing() {
        let ini = "libraryScope = \"C:\\a\" \"C:\\b\"\n\
            DavUrlNamespace = https://x.sharepoint.com/a\n\
            DavUrlNamespace = https://x.sharepoint.com/b\n";
        assert!(mappings_from_ini(ini).is_empty());
    }

    #[test]
    fn personal_urls_survive_non_ascii_case_changes() {
        // `İ` lowercases to a longer string; byte offsets must stay valid.
        let value = "İİ https://D.docs.live.net/ABC123 end";
        assert_eq!(
            personal_urls(value),
            vec!["https://d.docs.live.net/ABC123".to_owned()]
        );
    }

    #[test]
    fn ini_decoding_handles_utf16_and_utf8() {
        let text = "libraryScope = \"C:\\a\"";
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            utf16.extend(unit.to_le_bytes());
        }
        assert_eq!(decode_ini(&utf16), text);
        assert_eq!(decode_ini(text.as_bytes()), text);
    }
}
