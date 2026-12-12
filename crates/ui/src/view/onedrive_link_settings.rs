//! The hand-registered OneDrive / SharePoint mapping table and its card on the
//! settings screen (Issue #815, phase 1 step 2).
//!
//! Every edit rewrites the whole table as the `onedrive_link_mappings` JSON
//! array and stores it; the menus resolve links each time they open, so no
//! further notification is needed.

use super::*;
use crate::onedrive_graph::{
    self, AuthError, ClientIdSource, GraphHttp, ShareScope, SignInAttempt, StoredTokens,
    TokenVault,
};
use crate::onedrive_link::parse_manual_mappings;
use gpui::{AppContext, Entity};
use gpui_component::input::{Input, InputEvent, InputState};
use std::sync::atomic::{AtomicBool, Ordering};

/// How long the browser sign-in may take before it is given up.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(180);

/// One editable row: the local folder and the web root it maps to.
pub(super) struct OneDriveLinkRow {
    local: Entity<InputState>,
    url: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

/// A browser sign-in that is waiting for the redirect.
struct PendingSignIn {
    id: u64,
    cancel: Arc<AtomicBool>,
    /// The generation the attempt's own credential write produced.
    saved: Arc<std::sync::Mutex<Option<u64>>>,
}

/// The sign-in half of the card (Issue #815 phase 2, step 1). Tokens are never
/// kept here: only the account label, which is not a secret.
#[derive(Default)]
pub(super) struct OneDriveAuthState {
    http: Option<Arc<dyn GraphHttp>>,
    vault: Option<TokenVault>,
    /// The signed-in account's label; `None` when signed out.
    signed_in: Option<String>,
    pending: Option<PendingSignIn>,
    next_attempt: u64,
    /// The result of the last sign-in / sign-out action.
    message: Option<String>,
    client_id_input: Option<Entity<InputState>>,
    _client_id_subscription: Option<Subscription>,
    /// The direct URL whose share link is issued once the sign-in that the
    /// "共有リンクをコピー" menu item started succeeds.
    share_after_sign_in: Option<String>,
    /// The share issue whose result may still be applied; an older one that
    /// finishes late must not overwrite the clipboard or the status.
    current_share: Option<u64>,
    next_share: u64,
}

impl EditorView {
    /// Connects the application's HTTPS transport and the OS credential store
    /// to the sign-in. Without it the card can only show the state.
    pub fn attach_graph_http(&mut self, http: Option<Arc<dyn GraphHttp>>) {
        self.onedrive_auth.vault = http.is_some().then(TokenVault::os);
        self.onedrive_auth.http = http;
    }

    /// Called when the settings screen opens: rebuilds the rows from the saved
    /// value (broken JSON gives no rows).
    pub(super) fn begin_onedrive_link_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_onedrive_auth_settings(window, cx);
        let rows = parse_manual_mappings(&self.settings.onedrive_link_mappings)
            .into_iter()
            .map(|mapping| {
                self.new_onedrive_link_row(
                    &mapping.local_root.to_string_lossy(),
                    &mapping.url_root,
                    window,
                    cx,
                )
            })
            .collect();
        self.onedrive_link_rows = rows;
    }

    fn new_onedrive_link_row(
        &mut self,
        local: &str,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> OneDriveLinkRow {
        let local_input: Entity<InputState> = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("ローカルのフォルダ")
                .default_value(local.to_owned())
        });
        let url_input: Entity<InputState> = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Web 側の URL")
                .default_value(url.to_owned())
        });
        let subscriptions = [&local_input, &url_input]
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |view, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        view.sync_onedrive_link_mappings(cx);
                    }
                })
            })
            .collect();
        OneDriveLinkRow {
            local: local_input,
            url: url_input,
            _subscriptions: subscriptions,
        }
    }

    /// The rows as the saved JSON array. Rows missing either value are left out.
    fn onedrive_link_rows_json(&self, cx: &Context<Self>) -> String {
        let entries: Vec<serde_json::Value> = self
            .onedrive_link_rows
            .iter()
            .filter_map(|row| {
                let local = row.local.read(cx).value().trim().to_owned();
                let url = row.url.read(cx).value().trim().to_owned();
                (!local.is_empty() && !url.is_empty())
                    .then(|| serde_json::json!({ "local": local, "url": url }))
            })
            .collect();
        if entries.is_empty() {
            String::new()
        } else {
            serde_json::Value::Array(entries).to_string()
        }
    }

    /// Stores the table after an edit. A failed earlier save leaves
    /// `settings_store_error` set, so the next edit retries even when the
    /// value did not change.
    pub(crate) fn sync_onedrive_link_mappings(&mut self, cx: &mut Context<Self>) {
        let json = self.onedrive_link_rows_json(cx);
        if self.settings.onedrive_link_mappings == json && self.settings_store_error.is_none() {
            return;
        }
        self.settings.onedrive_link_mappings = json;
        self.store_settings();
        cx.notify();
    }

    /// Whether one of the card's inputs owns the keyboard focus, so Escape
    /// stays with the input instead of leaving the settings screen.
    pub(super) fn onedrive_link_input_has_focus(&self, window: &Window, cx: &App) -> bool {
        let row_focused = self.onedrive_link_rows.iter().any(|row| {
            [&row.local, &row.url]
                .into_iter()
                .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
        });
        row_focused
            || self
                .onedrive_auth
                .client_id_input
                .as_ref()
                .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window))
    }

    /// Opens the sign-in half of the card: a fresh client ID input and the
    /// stored sign-in state.
    fn begin_onedrive_auth_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let client_id = self.settings.onedrive_client_id.clone();
        let input: Entity<InputState> = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("クライアント ID (任意)")
                .default_value(client_id)
        });
        let subscription = cx.subscribe(&input, |view, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let value = input.read(cx).value().to_string();
                view.set_onedrive_client_id(&value, cx);
            }
        });
        self.onedrive_auth.client_id_input = Some(input);
        self.onedrive_auth._client_id_subscription = Some(subscription);
        self.reload_onedrive_sign_in_state();
    }

    /// Reads who is signed in from the credential store.
    fn reload_onedrive_sign_in_state(&mut self) {
        let Some(vault) = self.onedrive_auth.vault.as_ref() else {
            self.onedrive_auth.signed_in = None;
            return;
        };
        match vault.load() {
            Ok(tokens) => {
                // Tokens issued to another client ID are not usable, so the
                // card shows signed out and offers the sign-in again.
                let current = onedrive_graph::effective_client_id(&self.settings.onedrive_client_id);
                self.onedrive_auth.signed_in = tokens
                    .filter(|tokens| current.as_deref() == Some(tokens.client_id.as_str()))
                    .as_ref()
                    .map(StoredTokens::account_label);
            }
            Err(error) => {
                self.onedrive_auth.signed_in = None;
                self.onedrive_auth.message = Some(error.to_string());
            }
        }
    }

    /// Stores the client ID override after an edit.
    pub(crate) fn set_onedrive_client_id(&mut self, value: &str, cx: &mut Context<Self>) {
        let value = value.trim();
        if self.settings.onedrive_client_id == value && self.settings_store_error.is_none() {
            return;
        }
        self.settings.onedrive_client_id = value.to_owned();
        self.store_settings();
        if self.onedrive_auth.pending.is_none() {
            self.reload_onedrive_sign_in_state();
        }
        cx.notify();
    }

    /// Stores the share link scope.
    pub(crate) fn set_onedrive_link_scope(&mut self, scope: ShareScope, cx: &mut Context<Self>) {
        if ShareScope::parse(&self.settings.onedrive_link_scope) == scope
            && self.settings.onedrive_link_scope == scope.as_str()
            && self.settings_store_error.is_none()
        {
            return;
        }
        self.settings.onedrive_link_scope = scope.as_str().to_owned();
        self.store_settings();
        cx.notify();
    }

    /// Starts the browser sign-in. The wait for the redirect and the token
    /// exchange run off the UI thread; the result lands in the status line.
    pub(crate) fn start_onedrive_sign_in(&mut self, cx: &mut Context<Self>) {
        if self.onedrive_auth.pending.is_some() {
            return;
        }
        let Some(client_id) = onedrive_graph::effective_client_id(&self.settings.onedrive_client_id)
        else {
            self.onedrive_auth.message = Some(AuthError::NoClientId.to_string());
            cx.notify();
            return;
        };
        let (Some(http), Some(vault)) = (
            self.onedrive_auth.http.clone(),
            self.onedrive_auth.vault.clone(),
        ) else {
            self.onedrive_auth.message = Some(AuthError::NoTransport.to_string());
            cx.notify();
            return;
        };
        let attempt = match SignInAttempt::begin(&client_id) {
            Ok(attempt) => attempt,
            Err(error) => {
                self.onedrive_auth.message = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let id = self.onedrive_auth.next_attempt;
        self.onedrive_auth.next_attempt = id.wrapping_add(1);
        self.onedrive_auth.pending = Some(PendingSignIn {
            id,
            cancel: attempt.cancel_handle(),
            saved: attempt.saved_handle(),
        });
        self.onedrive_auth.message =
            Some("ブラウザでサインインしてください。完了するとここに反映されます".to_owned());
        cx.open_url(attempt.authorize_url());
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { attempt.complete(&*http, &vault, SIGN_IN_TIMEOUT) })
                .await;
            let _ = view.update(cx, |view, cx| view.finish_onedrive_sign_in(id, result, cx));
        })
        .detach();
    }

    fn finish_onedrive_sign_in(
        &mut self,
        id: u64,
        result: Result<StoredTokens, AuthError>,
        cx: &mut Context<Self>,
    ) {
        // A cancelled or replaced attempt has nothing left to report.
        if self.onedrive_auth.pending.as_ref().map(|pending| pending.id) != Some(id) {
            return;
        }
        self.onedrive_auth.pending = None;
        let follow_up = self.onedrive_auth.share_after_sign_in.take();
        match result {
            Ok(tokens) => {
                self.onedrive_auth.signed_in = Some(tokens.account_label());
                self.onedrive_auth.message = Some("サインインしました".to_owned());
                if let Some(direct_url) = follow_up {
                    self.begin_onedrive_share(direct_url, cx);
                }
            }
            Err(error) => {
                if follow_up.is_some() {
                    self.status = Some(format!("共有リンクを発行できませんでした: {error}"));
                }
                self.onedrive_auth.message = Some(error.to_string());
            }
        }
        cx.notify();
    }

    /// Ends a sign-in that is waiting for the browser.
    pub(crate) fn cancel_onedrive_sign_in(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.onedrive_auth.pending.take() {
            pending.cancel.store(true, Ordering::SeqCst);
            // The attempt may have saved its tokens just before the flag was
            // set; withdraw exactly those (never another attempt's).
            let discard = self
                .onedrive_auth
                .vault
                .as_ref()
                .map(|vault| vault.discard_sign_in(&pending.saved));
            self.reload_onedrive_sign_in_state();
            self.onedrive_auth.message = Some(match discard {
                Some(Err(error)) => error.to_string(),
                _ => AuthError::Cancelled.to_string(),
            });
            if self.onedrive_auth.share_after_sign_in.take().is_some() {
                self.status = Some(format!(
                    "共有リンクを発行できませんでした: {}",
                    AuthError::Cancelled
                ));
            }
            cx.notify();
        }
    }

    /// The "共有リンクをコピー" action: resolves `path` to its direct URL and
    /// issues a share link for it. A signed-out user is signed in first and the
    /// issue then continues.
    pub(super) fn copy_onedrive_share_link(
        &mut self,
        path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.file_tab_context_menu = None;
        let Some(direct_url) = path.and_then(|path| self.onedrive_link_for(&path)) else {
            self.status = Some("共有リンクを作成できません".to_owned());
            cx.notify();
            return;
        };
        self.begin_onedrive_share(direct_url, cx);
    }

    fn begin_onedrive_share(&mut self, direct_url: String, cx: &mut Context<Self>) {
        let Some(client_id) = onedrive_graph::effective_client_id(&self.settings.onedrive_client_id)
        else {
            self.status = Some(format!(
                "共有リンクを発行できませんでした: {}",
                AuthError::NoClientId
            ));
            cx.notify();
            return;
        };
        let (Some(http), Some(vault)) = (
            self.onedrive_auth.http.clone(),
            self.onedrive_auth.vault.clone(),
        ) else {
            self.status = Some(format!(
                "共有リンクを発行できませんでした: {}",
                AuthError::NoTransport
            ));
            cx.notify();
            return;
        };
        match vault.load() {
            Ok(Some(tokens)) if tokens.client_id == client_id => {
                self.issue_onedrive_share_link(direct_url, client_id, http, vault, cx)
            }
            // Signed out, or signed in under another client ID: sign in again.
            Ok(_) => {
                if self.onedrive_auth.pending.is_some() {
                    self.status = Some(
                        "サインインの完了後にもう一度「共有リンクをコピー」を選んでください"
                            .to_owned(),
                    );
                    cx.notify();
                    return;
                }
                self.onedrive_auth.share_after_sign_in = Some(direct_url);
                self.start_onedrive_sign_in(cx);
                if self.onedrive_auth.pending.is_some() {
                    self.status = Some(
                        "ブラウザでサインインしてください。完了すると共有リンクを発行します"
                            .to_owned(),
                    );
                } else {
                    self.onedrive_auth.share_after_sign_in = None;
                    let reason = self
                        .onedrive_auth
                        .message
                        .clone()
                        .unwrap_or_else(|| AuthError::NotSignedIn.to_string());
                    self.status = Some(format!("共有リンクを発行できませんでした: {reason}"));
                }
                cx.notify();
            }
            Err(error) => {
                self.status = Some(format!("共有リンクを発行できませんでした: {error}"));
                cx.notify();
            }
        }
    }

    /// Resolves the item and calls `createLink` off the UI thread; the result
    /// lands in the status line and, on success, on the clipboard.
    fn issue_onedrive_share_link(
        &mut self,
        direct_url: String,
        client_id: String,
        http: Arc<dyn GraphHttp>,
        vault: TokenVault,
        cx: &mut Context<Self>,
    ) {
        let scope = ShareScope::parse(&self.settings.onedrive_link_scope);
        let share_id = self.onedrive_auth.next_share;
        self.onedrive_auth.next_share = share_id.wrapping_add(1);
        self.onedrive_auth.current_share = Some(share_id);
        self.status = Some("共有リンクを発行しています…".to_owned());
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::onedrive_share::create_share_link(
                        &*http,
                        &vault,
                        &client_id,
                        &direct_url,
                        scope,
                        onedrive_graph::unix_now(),
                    )
                })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.finish_onedrive_share(share_id, result, cx)
            });
        })
        .detach();
    }

    fn finish_onedrive_share(
        &mut self,
        share_id: u64,
        result: Result<String, crate::onedrive_share::ShareError>,
        cx: &mut Context<Self>,
    ) {
        // A newer request replaced this one: its result is stale.
        if self.onedrive_auth.current_share != Some(share_id) {
            return;
        }
        self.onedrive_auth.current_share = None;
        match result {
            Ok(link) => {
                cx.write_to_clipboard(ClipboardItem::new_string(link));
                self.status = Some("共有リンクをコピーしました".to_owned());
            }
            Err(error) => {
                self.status = Some(format!("共有リンクを発行できませんでした: {error}"));
            }
        }
        cx.notify();
    }

    /// Removes the stored tokens.
    pub(crate) fn sign_out_of_onedrive(&mut self, cx: &mut Context<Self>) {
        self.cancel_onedrive_sign_in(cx);
        let Some(vault) = self.onedrive_auth.vault.as_ref() else {
            self.onedrive_auth.signed_in = None;
            cx.notify();
            return;
        };
        match vault.clear() {
            Ok(()) => {
                self.onedrive_auth.signed_in = None;
                self.onedrive_auth.message = Some("サインアウトしました".to_owned());
            }
            Err(error) => self.onedrive_auth.message = Some(error.to_string()),
        }
        cx.notify();
    }

    fn onedrive_client_id_note(&self) -> &'static str {
        match onedrive_graph::client_id_source(&self.settings.onedrive_client_id) {
            ClientIdSource::Override => "入力したクライアント ID を使います",
            ClientIdSource::Bundled => {
                "Hane 同梱のクライアント ID を使います。別の ID を使う場合だけ入力してください"
            }
            ClientIdSource::Missing => {
                "サインインにはクライアント ID の入力が必要です"
            }
        }
    }

    fn onedrive_sign_in_line(&self) -> String {
        if self.onedrive_auth.pending.is_some() {
            return "サインイン中".to_owned();
        }
        match &self.onedrive_auth.signed_in {
            Some(account) => format!("サインイン済み: {account}"),
            None => "未サインイン".to_owned(),
        }
    }

    /// Sign-in state and buttons, the share scope and the client ID input.
    fn onedrive_auth_controls(&self, cx: &mut Context<Self>) -> gpui::Div {
        let muted = rgb(self.theme.quote_foreground);
        let view = cx.entity();
        let missing_client_id =
            onedrive_graph::client_id_source(&self.settings.onedrive_client_id)
                == ClientIdSource::Missing;
        let action = if self.onedrive_auth.pending.is_some() {
            let view = view.clone();
            Button::new("settings-onedrive-signin-cancel")
                .label("取り消す")
                .ghost()
                .on_click(move |_, _window, app| {
                    view.update(app, |view, cx| view.cancel_onedrive_sign_in(cx));
                })
        } else if self.onedrive_auth.signed_in.is_some() {
            let view = view.clone();
            Button::new("settings-onedrive-signout")
                .label("サインアウト")
                .ghost()
                .on_click(move |_, _window, app| {
                    view.update(app, |view, cx| view.sign_out_of_onedrive(cx));
                })
        } else {
            let view = view.clone();
            Button::new("settings-onedrive-signin")
                .label("サインイン")
                .ghost()
                .disabled(missing_client_id)
                .on_click(move |_, _window, app| {
                    view.update(app, |view, cx| view.start_onedrive_sign_in(cx));
                })
        };
        let scope = ShareScope::parse(&self.settings.onedrive_link_scope);
        let scope_buttons = [ShareScope::Organization, ShareScope::Anonymous].map(|option| {
            let view = view.clone();
            Button::new(format!("settings-onedrive-scope-{}", option.as_str()))
                .label(option.label())
                .ghost()
                .selected(scope == option)
                .on_click(move |_, _window, app| {
                    view.update(app, |view, cx| view.set_onedrive_link_scope(option, cx));
                })
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("settings-onedrive-auth-status")
                            .debug_selector(|| "settings-onedrive-auth-status".to_owned())
                            .flex_1()
                            .child(self.onedrive_sign_in_line()),
                    )
                    .child(action),
            )
            .children(self.onedrive_auth.message.as_ref().map(|message| {
                div()
                    .id("settings-onedrive-auth-message")
                    .debug_selector(|| "settings-onedrive-auth-message".to_owned())
                    .text_color(muted)
                    .child(message.clone())
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child("共有リンクの範囲")
                    .children(scope_buttons),
            )
            .children(
                self.onedrive_auth
                    .client_id_input
                    .as_ref()
                    .map(|input| div().child(Input::new(input))),
            )
            .child(
                div()
                    .id("settings-onedrive-client-id-note")
                    .debug_selector(|| "settings-onedrive-client-id-note".to_owned())
                    .text_color(muted)
                    .child(self.onedrive_client_id_note()),
            )
    }

    fn add_onedrive_link_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let row = self.new_onedrive_link_row("", "", window, cx);
        self.onedrive_link_rows.push(row);
        cx.notify();
    }

    fn remove_onedrive_link_row(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.onedrive_link_rows.len() {
            self.onedrive_link_rows.remove(index);
            self.sync_onedrive_link_mappings(cx);
        }
        cx.notify();
    }

    fn onedrive_link_status_line(&self) -> String {
        match &self.settings_store_error {
            Some(error) => format!("保存に失敗しました: {error}"),
            None => "編集すると自動で保存されます".to_owned(),
        }
    }

    /// The rows, the add button and the status line of the card.
    pub(super) fn onedrive_link_controls(&self, cx: &mut Context<Self>) -> gpui::Div {
        let muted = rgb(self.theme.quote_foreground);
        let view = cx.entity();
        let rows = self
            .onedrive_link_rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let view = view.clone();
                div()
                    .id(format!("settings-onedrive-link-row-{index}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Input::new(&row.local)))
                    .child(div().flex_1().min_w_0().child(Input::new(&row.url)))
                    .child(
                        Button::new(format!("settings-onedrive-link-remove-{index}"))
                            .label("削除")
                            .ghost()
                            .on_click(move |_, _window, app| {
                                view.update(app, |view, cx| {
                                    view.remove_onedrive_link_row(index, cx);
                                });
                            }),
                    )
            });
        let add_view = view.clone();
        let auth = self.onedrive_auth_controls(cx);
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(auth)
            .children(rows)
            .child(
                div().flex().flex_row().child(
                    Button::new("settings-onedrive-link-add")
                        .label("対応を追加")
                        .ghost()
                        .on_click(move |_, window, app| {
                            add_view.update(app, |view, cx| {
                                view.add_onedrive_link_row(window, cx);
                            });
                        }),
                ),
            )
            .child(
                div()
                    .id("settings-onedrive-link-status")
                    .debug_selector(|| "settings-onedrive-link-status".to_owned())
                    .text_color(muted)
                    .child(self.onedrive_link_status_line()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_row(
        view: &gpui::Entity<EditorView>,
        index: usize,
        local: &str,
        url: &str,
        cx: &mut gpui::VisualTestContext,
    ) {
        view.update_in(cx, |view, window, cx| {
            let (local_input, url_input) = {
                let row = &view.onedrive_link_rows[index];
                (row.local.clone(), row.url.clone())
            };
            local_input.update(cx, |state, cx| state.set_value(local.to_owned(), window, cx));
            url_input.update(cx, |state, cx| state.set_value(url.to_owned(), window, cx));
            view.sync_onedrive_link_mappings(cx);
        });
    }

    #[gpui::test]
    fn editing_rows_is_saved_as_json_and_deleting_and_adding_work(cx: &mut gpui::TestAppContext) {
        let stores = StateStores::memory();
        let seed = stores.clone();
        let (view, cx) = cx.add_window_view(move |_, cx| {
            EditorView::from_sessions(
                SessionSet::with_untitled("", "Untitled"),
                Arc::new(OsFileService),
                seed,
                cx,
            )
        });
        view.update_in(cx, |view, window, cx| {
            view.begin_onedrive_link_settings(window, cx);
            assert!(view.onedrive_link_rows.is_empty());
            view.add_onedrive_link_row(window, cx);
            view.add_onedrive_link_row(window, cx);
        });
        set_row(&view, 0, "/sync/a", "https://example.com/a", cx);
        set_row(&view, 1, "/sync/b", "https://example.com/b", cx);
        let expected = serde_json::json!([
            {"local": "/sync/a", "url": "https://example.com/a"},
            {"local": "/sync/b", "url": "https://example.com/b"},
        ]);
        let stored = stores.settings().load().onedrive_link_mappings;
        assert_eq!(serde_json::from_str::<serde_json::Value>(&stored).unwrap(), expected);

        // A blank extra row is not saved.
        view.update_in(cx, |view, window, cx| view.add_onedrive_link_row(window, cx));
        view.update(cx, |view, cx| view.sync_onedrive_link_mappings(cx));
        assert_eq!(stores.settings().load().onedrive_link_mappings, stored);

        view.update(cx, |view, cx| view.remove_onedrive_link_row(0, cx));
        let stored = stores.settings().load().onedrive_link_mappings;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stored).unwrap(),
            serde_json::json!([{"local": "/sync/b", "url": "https://example.com/b"}])
        );
        view.update(cx, |view, cx| view.remove_onedrive_link_row(0, cx));
        assert_eq!(stores.settings().load().onedrive_link_mappings, "");
    }

    #[gpui::test]
    fn saved_rows_come_back_when_the_card_opens_again(cx: &mut gpui::TestAppContext) {
        let stores = StateStores::memory();
        let seed = stores.clone();
        let (view, cx) = cx.add_window_view(move |_, cx| {
            EditorView::from_sessions(
                SessionSet::with_untitled("", "Untitled"),
                Arc::new(OsFileService),
                seed,
                cx,
            )
        });
        view.update_in(cx, |view, window, cx| {
            view.begin_onedrive_link_settings(window, cx);
            view.add_onedrive_link_row(window, cx);
        });
        set_row(&view, 0, "/sync/日本語 dir", "https://example.com/x", cx);

        let saved = stores.settings().load();
        let (reopened, cx) = cx.add_window_view(move |_, cx| {
            EditorView::from_sessions(
                SessionSet::with_untitled("", "Untitled"),
                Arc::new(OsFileService),
                {
                    let reopened = StateStores::memory();
                    reopened.settings().store(&saved).unwrap();
                    reopened
                },
                cx,
            )
        });
        reopened.update_in(cx, |view, window, cx| {
            view.begin_onedrive_link_settings(window, cx);
            assert_eq!(view.onedrive_link_rows.len(), 1);
            let row = &view.onedrive_link_rows[0];
            assert_eq!(row.local.read(cx).value().to_string(), "/sync/日本語 dir");
            assert_eq!(row.url.read(cx).value().to_string(), "https://example.com/x");
        });
    }

    fn isolated_view(
        stores: StateStores,
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<EditorView>, &mut gpui::VisualTestContext) {
        cx.add_window_view(move |_, cx| {
            EditorView::from_sessions(
                SessionSet::with_untitled("", "Untitled"),
                Arc::new(OsFileService),
                stores,
                cx,
            )
        })
    }

    #[gpui::test]
    fn the_share_scope_defaults_to_organization_and_is_saved(cx: &mut gpui::TestAppContext) {
        let stores = StateStores::memory();
        let (view, cx) = isolated_view(stores.clone(), cx);
        view.update(cx, |view, _| {
            assert_eq!(
                ShareScope::parse(&view.settings.onedrive_link_scope),
                ShareScope::Organization
            );
        });
        view.update(cx, |view, cx| {
            view.set_onedrive_link_scope(ShareScope::Anonymous, cx);
        });
        assert_eq!(stores.settings().load().onedrive_link_scope, "anonymous");
        view.update(cx, |view, cx| {
            view.set_onedrive_link_scope(ShareScope::Organization, cx);
        });
        assert_eq!(
            ShareScope::parse(&stores.settings().load().onedrive_link_scope),
            ShareScope::Organization
        );
    }

    #[gpui::test]
    fn the_client_id_override_is_saved_and_trimmed(cx: &mut gpui::TestAppContext) {
        let stores = StateStores::memory();
        let (view, cx) = isolated_view(stores.clone(), cx);
        view.update(cx, |view, cx| view.set_onedrive_client_id("  my-client  ", cx));
        assert_eq!(stores.settings().load().onedrive_client_id, "my-client");
        view.update(cx, |view, cx| view.set_onedrive_client_id("", cx));
        assert_eq!(stores.settings().load().onedrive_client_id, "");
    }

    #[gpui::test]
    fn sign_in_without_a_client_id_explains_why_and_does_not_start(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = isolated_view(StateStores::memory(), cx);
        view.update_in(cx, |view, window, cx| {
            view.begin_onedrive_link_settings(window, cx);
            view.start_onedrive_sign_in(cx);
            assert!(view.onedrive_auth.pending.is_none());
            let message = view.onedrive_auth.message.clone().unwrap_or_default();
            assert!(message.contains("クライアント ID"));
            assert!(view.onedrive_client_id_note().contains("クライアント ID"));
            let _ = view.onedrive_link_controls(cx);
        });
    }

    #[gpui::test]
    fn the_card_shows_the_stored_account_and_sign_out_removes_it(cx: &mut gpui::TestAppContext) {
        let (view, cx) = isolated_view(StateStores::memory(), cx);
        let vault = TokenVault::new(Arc::new(hane_ai::FakeCredentialStore::new()));
        vault
            .save(&StoredTokens {
                access_token: "AT".to_owned(),
                refresh_token: "RT".to_owned(),
                expires_at: 1,
                account: "山田 太郎".to_owned(),
                client_id: "cid".to_owned(),
            })
            .unwrap();
        view.update_in(cx, |view, window, cx| {
            view.onedrive_auth.vault = Some(vault.clone());
            view.settings.onedrive_client_id = "cid".to_owned();
            view.begin_onedrive_link_settings(window, cx);
            assert_eq!(view.onedrive_sign_in_line(), "サインイン済み: 山田 太郎");
            // Another client ID: the old sign-in is not shown as usable.
            view.set_onedrive_client_id("other", cx);
            assert_eq!(view.onedrive_sign_in_line(), "未サインイン");
            view.set_onedrive_client_id("cid", cx);
            assert_eq!(view.onedrive_sign_in_line(), "サインイン済み: 山田 太郎");
            view.sign_out_of_onedrive(cx);
            assert_eq!(view.onedrive_sign_in_line(), "未サインイン");
            assert_eq!(vault.load().unwrap(), None);
            let _ = view.onedrive_link_controls(cx);
        });
    }

    #[gpui::test]
    fn a_stale_sign_in_result_is_ignored(cx: &mut gpui::TestAppContext) {
        let (view, cx) = isolated_view(StateStores::memory(), cx);
        view.update(cx, |view, cx| {
            view.onedrive_auth.pending = Some(PendingSignIn {
                id: 2,
                cancel: Arc::new(AtomicBool::new(false)),
                saved: Arc::new(std::sync::Mutex::new(None)),
            });
            let tokens = StoredTokens {
                access_token: "AT".to_owned(),
                refresh_token: "RT".to_owned(),
                expires_at: 1,
                account: "A".to_owned(),
                client_id: "cid".to_owned(),
            };
            view.finish_onedrive_sign_in(1, Ok(tokens.clone()), cx);
            assert!(view.onedrive_auth.pending.is_some());
            assert_eq!(view.onedrive_auth.signed_in, None);
            view.finish_onedrive_sign_in(2, Ok(tokens), cx);
            assert!(view.onedrive_auth.pending.is_none());
            assert_eq!(view.onedrive_auth.signed_in.as_deref(), Some("A"));
            view.onedrive_auth.pending = Some(PendingSignIn {
                id: 3,
                cancel: Arc::new(AtomicBool::new(false)),
                saved: Arc::new(std::sync::Mutex::new(None)),
            });
            view.finish_onedrive_sign_in(3, Err(AuthError::Timeout), cx);
            assert_eq!(
                view.onedrive_auth.message.as_deref(),
                Some("サインインがタイムアウトしました")
            );
        });
    }

    #[gpui::test]
    fn a_finished_share_copies_the_link_and_a_failed_one_only_reports(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = isolated_view(StateStores::memory(), cx);
        view.update(cx, |view, cx| {
            view.onedrive_auth.current_share = Some(1);
            view.finish_onedrive_share(
                1,
                Err(crate::onedrive_share::ShareError::BadResponse),
                cx,
            );
            assert!(
                view.status
                    .as_deref()
                    .is_some_and(|status| status.starts_with("共有リンクを発行できませんでした"))
            );
        });
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), None);
        view.update(cx, |view, cx| {
            view.onedrive_auth.current_share = Some(3);
            view.finish_onedrive_share(3, Ok("https://1drv.ms/t/s!abc".to_owned()), cx);
            assert_eq!(view.status.as_deref(), Some("共有リンクをコピーしました"));
        });
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("https://1drv.ms/t/s!abc".to_owned())
        );
        // A stale completion (an older request) changes nothing.
        view.update(cx, |view, cx| {
            view.onedrive_auth.current_share = Some(5);
            view.finish_onedrive_share(4, Ok("https://1drv.ms/t/s!old".to_owned()), cx);
        });
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("https://1drv.ms/t/s!abc".to_owned())
        );
    }

    #[gpui::test]
    fn a_cancelled_sign_in_drops_the_pending_share_and_says_so(cx: &mut gpui::TestAppContext) {
        let (view, cx) = isolated_view(StateStores::memory(), cx);
        view.update(cx, |view, cx| {
            view.onedrive_auth.pending = Some(PendingSignIn {
                id: 1,
                cancel: Arc::new(AtomicBool::new(false)),
                saved: Arc::new(std::sync::Mutex::new(None)),
            });
            view.onedrive_auth.share_after_sign_in = Some("https://d.docs.live.net/A/b".into());
            view.cancel_onedrive_sign_in(cx);
            assert!(view.onedrive_auth.share_after_sign_in.is_none());
            assert!(
                view.status
                    .as_deref()
                    .is_some_and(|status| status.contains("サインインを取り消しました"))
            );
        });
    }

    #[gpui::test]
    fn broken_json_opens_as_an_empty_card(cx: &mut gpui::TestAppContext) {
        let stores = StateStores::memory();
        stores
            .settings()
            .store(&hane_session::Settings {
                onedrive_link_mappings: "{not json".to_owned(),
                ..hane_session::Settings::default()
            })
            .unwrap();
        let (view, cx) = cx.add_window_view(move |_, cx| {
            EditorView::from_sessions(
                SessionSet::with_untitled("", "Untitled"),
                Arc::new(OsFileService),
                stores,
                cx,
            )
        });
        view.update_in(cx, |view, window, cx| {
            view.begin_onedrive_link_settings(window, cx);
            assert!(view.onedrive_link_rows.is_empty());
            let _ = view.onedrive_link_controls(cx);
        });
    }
}
