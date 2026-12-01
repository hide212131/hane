//! The body font setting and its card on the settings screen (Issue #804, B2).
//!
//! The typed name is only applied when the user commits it (a candidate click,
//! or Enter / leaving the field while the text names an installed family), so a
//! half-typed name never triggers a re-layout.

use super::*;
use crate::body_font::{
    BodyFontStatus, KAISHO_SUGGESTIONS, filter_catalog, names_match, resolve_body_font,
};
use gpui::{AppContext, Entity};
use gpui_component::input::{Input, InputEvent, InputState};

/// Candidate rows shown under the input.
const MAX_CANDIDATES: usize = 6;

impl EditorView {
    /// Called when the settings screen opens: puts the saved name in the input
    /// and refreshes the installed family list in the background.
    pub(super) fn begin_body_font_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let family = self.settings.body_font_family.clone();
        if let Some(input) = &self.body_font_input {
            input.update(cx, |state, cx| state.set_value(family, window, cx));
        } else {
            let input: Entity<InputState> = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("システム標準")
                    .default_value(family)
            });
            let subscription =
                cx.subscribe(&input, |view, input, event: &InputEvent, cx| match event {
                    InputEvent::Change | InputEvent::Focus => cx.notify(),
                    InputEvent::PressEnter { .. } | InputEvent::Blur => {
                        let text = input.read(cx).value().to_string();
                        view.commit_body_font_input(&text, cx);
                        cx.notify();
                    }
                });
            self.body_font_input = Some(input);
            self._body_font_input_subscription = Some(subscription);
        }
        let text_system = Arc::clone(cx.text_system());
        cx.spawn(async move |view, cx| {
            let names = cx
                .background_executor()
                .spawn(async move { text_system.all_font_names() })
                .await;
            let _ = view.update(cx, |view, cx| view.install_font_catalog(names, cx));
        })
        .detach();
    }

    /// Keeps the fetched family list and re-resolves the saved name against it
    /// (a font installed since startup becomes available).
    fn install_font_catalog(&mut self, names: Vec<String>, cx: &mut Context<Self>) {
        let names = Arc::new(names);
        let resolved = resolve_body_font(
            &self.settings.body_font_family,
            &names,
            self.body_font.epoch,
        );
        self.font_catalog = Some(names);
        if resolved.font != self.body_font.font || resolved.status != self.body_font.status {
            self.body_font = resolved;
        }
        cx.notify();
    }

    /// Applies and stores `family` ("" = system default). Display only: the
    /// document, its revision, selection and history are untouched; the next
    /// render sees a new font revision and lays rows out again.
    pub(crate) fn apply_body_font(&mut self, family: &str, cx: &mut Context<Self>) {
        let family = family.trim();
        // A failed earlier save leaves `settings_store_error` set; re-applying
        // the same family then retries the save instead of returning early.
        if self.settings.body_font_family == family && self.settings_store_error.is_none() {
            return;
        }
        let names = match &self.font_catalog {
            Some(names) => names.clone(),
            None => {
                let names = Arc::new(cx.text_system().all_font_names());
                self.font_catalog = Some(names.clone());
                names
            }
        };
        self.body_font = resolve_body_font(family, &names, self.body_font.epoch);
        self.settings.body_font_family = family.to_owned();
        self.store_settings();
        cx.notify();
    }

    /// Enter / blur: applies only an empty field (back to the default) or a
    /// text that names an installed family.
    fn commit_body_font_input(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = text.trim();
        let names_an_installed_family = self
            .font_catalog
            .as_ref()
            .is_some_and(|names| names.iter().any(|name| names_match(text, name)));
        if text.is_empty() || names_an_installed_family {
            self.apply_body_font(text, cx);
        }
    }

    fn choose_body_font(&mut self, family: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.body_font_input {
            let shown = family.clone();
            input.update(cx, |state, cx| state.set_value(shown, window, cx));
        }
        self.apply_body_font(&family, cx);
    }

    fn body_font_status_line(&self) -> String {
        match &self.body_font.status {
            BodyFontStatus::SystemDefault => "使用中: システム標準".to_owned(),
            BodyFontStatus::Found(family) => format!("使用中: {family}"),
            BodyFontStatus::Missing(requested) => {
                format!("『{requested}』が見つからないため、システム標準で表示しています")
            }
        }
    }

    /// The input, the candidate rows and the status line of the card.
    pub(super) fn body_font_controls(&self, cx: &mut Context<Self>) -> gpui::Div {
        let muted = rgb(self.theme.quote_foreground);
        let hover_background = rgb(self.theme.sidebar_active_background);
        let text = self
            .body_font_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default();
        let catalog = self.font_catalog.clone();
        let installed = |family: &str| {
            catalog
                .as_ref()
                .is_some_and(|names| names.iter().any(|name| names_match(family, name)))
        };
        // (label, family to apply, how to get it when it is not installed)
        let rows: Vec<(String, String, Option<&'static str>)> = if text.trim().is_empty() {
            KAISHO_SUGGESTIONS
                .iter()
                .map(|(label, family, hint)| {
                    (
                        (*label).to_owned(),
                        (*family).to_owned(),
                        (!installed(family)).then_some(*hint),
                    )
                })
                .collect()
        } else {
            catalog
                .as_ref()
                .map(|names| filter_catalog(names, &text, MAX_CANDIDATES))
                .unwrap_or_default()
                .into_iter()
                .map(|name| (name.clone(), name, None))
                .collect()
        };
        let view = cx.entity();
        let row_elements = rows
            .into_iter()
            .take(MAX_CANDIDATES)
            .enumerate()
            .map(|(index, (label, family, hint))| {
                let view = view.clone();
                let available = hint.is_none();
                div()
                    .id(format!("settings-body-font-option-{index}"))
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded_sm()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .when(available, |row| {
                        row.cursor_pointer()
                            .hover(move |style| style.bg(hover_background))
                            .on_click(move |_, window, app| {
                                let family = family.clone();
                                view.update(app, |view, cx| {
                                    view.choose_body_font(family, window, cx);
                                });
                            })
                    })
                    .when(!available, |row| row.opacity(0.5))
                    .child(label)
                    .children(
                        hint.map(|hint| div().text_color(muted).child(format!("— {hint}"))),
                    )
            });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .children(self.body_font_input.as_ref().map(Input::new))
            .child(div().flex().flex_col().children(row_elements))
            .child(
                div()
                    .id("settings-body-font-status")
                    .debug_selector(|| "settings-body-font-status".to_owned())
                    .text_color(muted)
                    .child(self.body_font_status_line()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body_font::BodyFont;

    fn catalog(names: &[&str]) -> Option<Arc<Vec<String>>> {
        Some(Arc::new(names.iter().map(|name| (*name).to_owned()).collect()))
    }

    #[gpui::test]
    fn applying_a_family_changes_the_font_but_not_the_document(cx: &mut gpui::TestAppContext) {
        let stores = StateStores::memory();
        let source = "# 見出し\n\n本文\n".to_owned();
        let seed = stores.clone();
        let (view, cx) = cx.add_window_view(move |_, cx| {
            EditorView::from_sessions(
                SessionSet::with_untitled(&source, "Untitled"),
                Arc::new(OsFileService),
                seed,
                cx,
            )
        });
        let document_state = |view: &EditorView| {
            (
                view.editor().document().revision(),
                view.sessions.active().is_dirty(),
                view.editor().selection(),
            )
        };
        let before = view.read_with(cx, |view, _| document_state(view));
        view.update(cx, |view, cx| {
            assert_eq!(view.body_font.status, BodyFontStatus::SystemDefault);
            view.font_catalog = catalog(&["Klee One", "Klee"]);
            view.apply_body_font("klee one", cx);
        });
        cx.update(|window, app| {
            let view = view.read(app);
            assert_eq!(
                view.body_font.status,
                BodyFontStatus::Found("Klee One".into())
            );
            let system = crate::shape::WindowShaper::new(window, view.zoom, &BodyFont::default());
            assert_ne!(
                view.body_shaper(window).font_revision(),
                system.font_revision()
            );
        });
        assert_eq!(before, view.read_with(cx, |view, _| document_state(view)));
        assert_eq!(stores.settings().load().body_font_family, "klee one");

        view.update(cx, |view, cx| view.apply_body_font("", cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.body_font.status, BodyFontStatus::SystemDefault);
        });
        assert_eq!(stores.settings().load().body_font_family, "");
    }

    #[gpui::test]
    fn an_uninstalled_name_is_reported_and_the_input_only_commits_installed_names(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, cx| EditorView::new("", "Untitled", cx));
        view.update(cx, |view, cx| {
            view.font_catalog = catalog(&["Klee One"]);
            view.commit_body_font_input("Kle", cx);
            assert_eq!(view.settings.body_font_family, "");
            view.commit_body_font_input("クレー One", cx);
            assert_eq!(view.settings.body_font_family, "クレー One");
            assert_eq!(
                view.body_font.status,
                BodyFontStatus::Found("Klee One".into())
            );
            // Typed or saved names that are gone resolve to the system font.
            view.install_font_catalog(vec!["Arial".to_owned()], cx);
            assert_eq!(
                view.body_font.status,
                BodyFontStatus::Missing("クレー One".into())
            );
            assert_eq!(view.body_font.font.family.as_ref(), ".SystemUIFont");
            assert_eq!(
                view.body_font_status_line(),
                "『クレー One』が見つからないため、システム標準で表示しています"
            );
        });
    }

    #[gpui::test]
    fn the_saved_family_is_resolved_at_startup(cx: &mut gpui::TestAppContext) {
        let stores = StateStores::memory();
        stores
            .settings()
            .store(&hane_session::Settings {
                body_font_family: "NoSuchFont".to_owned(),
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
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.body_font.status,
                BodyFontStatus::Missing("NoSuchFont".into())
            );
            assert!(view.font_catalog.is_some());
        });
    }
}
