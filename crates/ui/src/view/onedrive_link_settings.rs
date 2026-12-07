//! The hand-registered OneDrive / SharePoint mapping table and its card on the
//! settings screen (Issue #815, phase 1 step 2).
//!
//! Every edit rewrites the whole table as the `onedrive_link_mappings` JSON
//! array and stores it; the menus resolve links each time they open, so no
//! further notification is needed.

use super::*;
use crate::onedrive_link::parse_manual_mappings;
use gpui::{AppContext, Entity};
use gpui_component::input::{Input, InputEvent, InputState};

/// One editable row: the local folder and the web root it maps to.
pub(super) struct OneDriveLinkRow {
    local: Entity<InputState>,
    url: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl EditorView {
    /// Called when the settings screen opens: rebuilds the rows from the saved
    /// value (broken JSON gives no rows).
    pub(super) fn begin_onedrive_link_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        self.onedrive_link_rows.iter().any(|row| {
            [&row.local, &row.url]
                .into_iter()
                .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
        })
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
        div()
            .flex()
            .flex_col()
            .gap_2()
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
