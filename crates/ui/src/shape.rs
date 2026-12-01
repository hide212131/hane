//! The window's text system behind the layout's [`LineShaper`].
//!
//! Layout decides where rows begin and end; only the font can say how wide a
//! stretch of text is. This is the whole of that dependency: presentation asks
//! four questions, this answers them with the same font policy the painted elements
//! use, so hit testing, the caret and the painted text cannot drift apart.

use crate::body_font::BodyFont;
use crate::line::{block_font_size, inline_display_for};
use crate::ranges::partition;
use gpui::{FontStyle, FontWeight, TextRun, TextStyle, Window, WindowTextSystem, px};
use hane_presentation::{BlockWeight, LineShaper, VisualLine};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

pub(crate) struct WindowShaper {
    text_system: Arc<WindowTextSystem>,
    style: TextStyle,
    /// The document zoom level (1.0 = 100%), folded into every font size this
    /// shaper reports. Kept here rather than in `line.rs` alone so wrap
    /// boundaries and glyph x positions — not just the painted glyph size —
    /// move with zoom.
    zoom: f32,
    /// [`BodyFont::epoch`]; see `font_revision`.
    font_epoch: u64,
    /// The window's own fallbacks, taken before the body font overrides them.
    /// Monospace runs use these so code glyphs missing from `ui-monospace` are
    /// not drawn with the body font's fallback list.
    monospace_fallbacks: Option<gpui::FontFallbacks>,
}

impl WindowShaper {
    /// `body_font` replaces the window's family, fallbacks and weight, so the
    /// shaper measures with exactly the font the body is painted with.
    pub(crate) fn new(window: &Window, zoom: f32, body_font: &BodyFont) -> Self {
        let mut style = window.text_style();
        let monospace_fallbacks = style.font_fallbacks.clone();
        style.font_family = body_font.font.family.clone();
        style.font_fallbacks = body_font.font.fallbacks.clone();
        style.font_weight = body_font.font.weight;
        Self {
            text_system: window.text_system().clone(),
            style,
            zoom,
            font_epoch: body_font.epoch,
            monospace_fallbacks,
        }
    }

    /// Stable key for every font property that can change wrapping or glyph x
    /// positions. Color and other paint-only text style fields are deliberately
    /// excluded, so a palette change does not discard valid geometry. Zoom is
    /// included because it scales the font size passed to every shape call
    /// below, which changes both wrap boundaries and glyph x positions exactly
    /// like a font family change would.
    pub(crate) fn font_revision(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.style.font().hash(&mut hasher);
        self.zoom.to_bits().hash(&mut hasher);
        // Fonts added at run time change glyphs under an unchanged family name.
        self.font_epoch.hash(&mut hasher);
        hasher.finish()
    }

    /// Font runs for one stretch of a line's visual text, split where the inline
    /// display policy changes. Lengths are relative to the stretch, which is what
    /// the text system expects.
    fn runs(&self, line: &VisualLine, fragment: &Range<usize>) -> Vec<TextRun> {
        let mut boundaries = Vec::new();
        for run in &line.style_runs {
            for at in [run.visual_range.start.0, run.visual_range.end.0] {
                if fragment.start < at && at < fragment.end {
                    boundaries.push(at);
                }
            }
        }
        let semibold = line.display().weight == BlockWeight::Semibold
            || line.table_row.as_ref().is_some_and(|table| table.header)
            || line.table_header;
        partition(fragment.clone(), boundaries)
            .into_iter()
            .map(|range| {
                let inline = inline_display_for(&range, &line.style_runs);
                let mut font = self.style.font();
                if semibold || inline.bold {
                    font.weight = if inline.bold {
                        FontWeight::BOLD
                    } else {
                        FontWeight::SEMIBOLD
                    };
                }
                if inline.italic {
                    font.style = FontStyle::Italic;
                }
                if inline.monospace {
                    font.family = "ui-monospace".into();
                    font.fallbacks = self.monospace_fallbacks.clone();
                }
                TextRun {
                    len: range.len(),
                    font,
                    color: self.style.color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }
            })
            .collect()
    }

    fn shape_fragment(&self, line: &VisualLine, fragment: &Range<usize>) -> gpui::ShapedLine {
        let runs = self.runs(line, fragment);
        self.text_system.shape_line(
            line.visual_text[fragment.clone()].to_owned().into(),
            px(block_font_size(line, self.zoom)),
            &runs,
            None,
        )
    }
}

impl LineShaper for WindowShaper {
    fn wrap_boundaries(&self, line: &VisualLine, fragment: Range<usize>, width: f32) -> Vec<usize> {
        if fragment.is_empty() {
            return Vec::new();
        }
        let runs = self.runs(line, &fragment);
        let Ok(wrapped) = self.text_system.shape_text(
            line.visual_text[fragment.clone()].to_owned().into(),
            px(block_font_size(line, self.zoom)),
            &runs,
            Some(px(width)),
            None,
        ) else {
            return Vec::new();
        };
        // The visual text of a presented line never contains a newline, so the
        // text system returns exactly one wrapped line.
        wrapped
            .first()
            .map(|line| {
                line.wrap_boundaries
                    .iter()
                    .filter_map(|boundary| {
                        let run = line.unwrapped_layout.runs.get(boundary.run_ix)?;
                        run.glyphs
                            .get(boundary.glyph_ix)
                            .map(|glyph| fragment.start + glyph.index)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn x_for_offset(&self, line: &VisualLine, fragment: Range<usize>, offset: usize) -> f32 {
        if fragment.is_empty() {
            return 0.0;
        }
        let offset = offset.clamp(fragment.start, fragment.end) - fragment.start;
        f32::from(self.shape_fragment(line, &fragment).x_for_index(offset))
    }

    fn offset_for_x(&self, line: &VisualLine, fragment: Range<usize>, x: f32) -> usize {
        if fragment.is_empty() {
            return fragment.start;
        }
        let start = fragment.start;
        start
            + self
                .shape_fragment(line, &fragment)
                .closest_index_for_x(px(x))
    }

    fn width_for_text(&self, line: &VisualLine, text: &str) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let mut font = self.style.font();
        if line.display().weight == BlockWeight::Semibold {
            font.weight = FontWeight::SEMIBOLD;
        }
        let run = TextRun {
            len: text.len(),
            font,
            color: self.style.color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        f32::from(
            self.text_system
                .shape_line(
                    text.to_owned().into(),
                    px(block_font_size(line, self.zoom)),
                    &[run],
                    None,
                )
                .x_for_index(text.len()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::{
        BlockPresentationRequest, DEFAULT_LINE_HEIGHT, DisclosurePolicy, presented_block,
    };
    use crate::view::EditorView;
    use hane_document::SourceOffset;
    use hane_editor::{Editor, Selection};
    use hane_markdown::BlockIndex;

    /// Issue #101 / PR #120 review: the earlier regression test asserted only
    /// `InlineDisplay::italic`, which is set one layer above the boundary this
    /// file owns. It never drove `WindowShaper::runs`, so a gap between "the
    /// render policy says italic" and "the `TextRun` GPUI/CoreText receives
    /// says italic" could pass unnoticed. This calls `runs` directly — the
    /// same private method `shape_fragment` and `wrap_boundaries` both use,
    /// and what `line.rs`'s painted `element.italic()`/`font_weight` mirrors
    /// for the non-shaped paint path — and checks a CJK run asks GPUI for the
    /// identical `FontStyle`/`FontWeight` as the equivalent ASCII run.
    #[gpui::test]
    fn cjk_and_ascii_emphasis_produce_the_same_font_style_at_the_shape_rs_boundary(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, cx) = cx.add_window_view(|_, cx| EditorView::new("", "Untitled", cx));

        cx.update(|window, _| {
            let shaper = WindowShaper::new(window, 1.0, &BodyFont::default());
            let editor = Editor::new("*漢字ひらがな* *ascii* **太字** **bold**");
            let index = BlockIndex::from_buffer(editor.document());
            let block = index.blocks().next().expect("one paragraph block");
            let visual = presented_block(BlockPresentationRequest {
                editor: &editor,
                block: &block,
                visible: &(0..usize::MAX),
                joined: None,
                list_projection: None,
                fence_height_projection: None,
                table_projection: None,
                forced_disclosure: None,
                line_height: DEFAULT_LINE_HEIGHT,
                disclosure_policy: DisclosurePolicy::Editing,
            })
            .expect("block presents");
            let line = &visual.lines[0];

            let range_of = |needle: &str| {
                let start = line.visual_text.find(needle).expect("needle present");
                start..start + needle.len()
            };

            let cjk_italic = shaper.runs(line, &range_of("漢字ひらがな"));
            let ascii_italic = shaper.runs(line, &range_of("ascii"));
            assert!(
                cjk_italic
                    .iter()
                    .all(|run| run.font.style == FontStyle::Italic),
                "the CJK run must reach GPUI as FontStyle::Italic, not just InlineDisplay::italic"
            );
            assert_eq!(
                cjk_italic
                    .iter()
                    .map(|run| run.font.style)
                    .collect::<Vec<_>>(),
                ascii_italic
                    .iter()
                    .map(|run| run.font.style)
                    .collect::<Vec<_>>(),
                "CJK and ASCII italic must request the same FontStyle"
            );

            let cjk_bold = shaper.runs(line, &range_of("太字"));
            let ascii_bold = shaper.runs(line, &range_of("bold"));
            assert!(
                cjk_bold
                    .iter()
                    .all(|run| run.font.weight == FontWeight::BOLD),
                "the CJK run must reach GPUI as FontWeight::BOLD, not just InlineDisplay::bold"
            );
            assert_eq!(
                cjk_bold
                    .iter()
                    .map(|run| run.font.weight)
                    .collect::<Vec<_>>(),
                ascii_bold
                    .iter()
                    .map(|run| run.font.weight)
                    .collect::<Vec<_>>(),
                "CJK and ASCII bold must request the same FontWeight"
            );
        });
    }

    /// Presents the first block of `source` in plain-text mode, with or without
    /// syntax coloring.
    fn plain_line(source: &str, highlighted: bool) -> VisualLine {
        let editor = Editor::new(source);
        let index = BlockIndex::from_buffer(editor.document());
        let block = index.blocks().next().expect("one block");
        let visual = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &(0..usize::MAX),
            joined: None,
            list_projection: None,
            fence_height_projection: None,
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: if highlighted {
                DisclosurePolicy::PlainHighlighted
            } else {
                DisclosurePolicy::Plain
            },
        })
        .expect("block presents");
        visual.lines[0].clone()
    }

    #[gpui::test]
    fn plain_highlight_bold_reaches_shape_runs(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, cx| EditorView::new("", "Untitled", cx));

        cx.update(|window, _| {
            let shaper = WindowShaper::new(window, 1.0, &BodyFont::default());
            let line = plain_line("# 見出し **b**", true);
            let range_of = |needle: &str| {
                let start = line.visual_text.find(needle).expect("needle present");
                start..start + needle.len()
            };
            let family = shaper.style.font().family;

            let text = shaper.runs(&line, &range_of("見出し"));
            assert!(!text.is_empty());
            assert!(text.iter().all(|run| run.font.weight == FontWeight::BOLD));
            let marker = shaper.runs(&line, &range_of("# "));
            assert!(marker.iter().all(|run| run.font.weight != FontWeight::BOLD));
            let all = shaper.runs(&line, &(0..line.visual_text.len()));
            assert!(all.iter().all(|run| run.font.family == family));
        });
    }

    #[gpui::test]
    fn plain_highlight_does_not_move_color_only_glyphs(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, cx| EditorView::new("", "Untitled", cx));

        cx.update(|window, _| {
            let shaper = WindowShaper::new(window, 1.0, &BodyFont::default());
            for source in ["a `b` c", "- a"] {
                let plain = plain_line(source, false);
                let colored = plain_line(source, true);
                assert!(!colored.style_runs.is_empty(), "{source:?} gets colored");
                assert_eq!(plain.visual_text, colored.visual_text);
                let len = plain.visual_text.len();
                for offset in 0..=len {
                    if !source.is_char_boundary(offset) {
                        continue;
                    }
                    let before = shaper.x_for_offset(&plain, 0..len, offset);
                    let after = shaper.x_for_offset(&colored, 0..len, offset);
                    assert!(
                        (before - after).abs() < 0.01,
                        "{source:?} offset {offset}: {before} vs {after}"
                    );
                }
            }
        });
    }

    #[gpui::test]
    fn plain_heading_caret_x_matches_painted_text(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, cx| EditorView::new("", "Untitled", cx));

        cx.update(|window, _| {
            let shaper = WindowShaper::new(window, 1.0, &BodyFont::default());
            let source = "# 見出し";
            let line = plain_line(source, true);
            let len = line.visual_text.len();
            for offset in 0..=len {
                if !source.is_char_boundary(offset) {
                    continue;
                }
                let x = shaper.x_for_offset(&line, 0..len, offset);
                assert_eq!(shaper.offset_for_x(&line, 0..len, x), offset, "offset {offset}");
            }
        });
    }

    #[gpui::test]
    fn disclosed_table_header_uses_the_same_semibold_metrics_as_painted_text(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, cx) = cx.add_window_view(|_, cx| EditorView::new("", "Untitled", cx));

        cx.update(|window, _| {
            let shaper = WindowShaper::new(window, 1.0, &BodyFont::default());
            let source = "| Header | body |\n| --- | --- |\n| value | cell |";
            let mut editor = Editor::new(source);
            editor
                .set_selection(Selection::caret(SourceOffset(
                    source.find("Header").expect("header cell"),
                )))
                .expect("selection is inside the document");
            let index = BlockIndex::from_buffer(editor.document());
            let block = index.blocks().next().expect("one table block");
            let visual = presented_block(BlockPresentationRequest {
                editor: &editor,
                block: &block,
                visible: &(0..usize::MAX),
                joined: None,
                list_projection: None,
                fence_height_projection: None,
                table_projection: index.table_projection(&block),
                forced_disclosure: None,
                line_height: 26.0,
                disclosure_policy: DisclosurePolicy::Editing,
            })
            .expect("table block presents");
            let line = &visual.lines[0];
            assert!(line.table_header);
            assert!(line.table_row.is_none());

            let runs = shaper.runs(line, &(0..line.visual_text.len()));
            assert!(!runs.is_empty());
            assert!(
                runs.iter()
                    .all(|run| run.font.weight == FontWeight::SEMIBOLD),
                "disclosed header shaping must use the painted semibold metrics"
            );
        });
    }

    fn kaisho_body_font(epoch: u64) -> BodyFont {
        let installed = ["Klee One", "Klee", "UD Digi Kyokasho N-R"].map(str::to_owned);
        crate::body_font::resolve_body_font("Klee One", &installed, epoch)
    }

    #[gpui::test]
    fn the_body_font_epoch_and_family_change_the_font_revision(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, cx| EditorView::new("", "Untitled", cx));

        cx.update(|window, _| {
            let revision = |body: &BodyFont| WindowShaper::new(window, 1.0, body).font_revision();
            let system = revision(&BodyFont::default());
            assert_eq!(system, revision(&BodyFont::system(0)));
            assert_ne!(system, revision(&BodyFont::system(1)));
            assert_ne!(system, revision(&kaisho_body_font(0)));
            assert_ne!(revision(&kaisho_body_font(0)), revision(&kaisho_body_font(1)));
        });
    }

    #[gpui::test]
    fn runs_carry_the_body_font_and_keep_monospace_and_weight_overrides(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, cx) = cx.add_window_view(|_, cx| EditorView::new("", "Untitled", cx));

        cx.update(|window, _| {
            let body = kaisho_body_font(0);
            let shaper = WindowShaper::new(window, 1.0, &body);
            let editor = Editor::new("本文 **太字** `code`");
            let index = BlockIndex::from_buffer(editor.document());
            let block = index.blocks().next().expect("one paragraph block");
            let visual = presented_block(BlockPresentationRequest {
                editor: &editor,
                block: &block,
                visible: &(0..usize::MAX),
                joined: None,
                list_projection: None,
                fence_height_projection: None,
                table_projection: None,
                forced_disclosure: None,
                line_height: DEFAULT_LINE_HEIGHT,
                disclosure_policy: DisclosurePolicy::Editing,
            })
            .expect("block presents");
            let line = &visual.lines[0];
            let range_of = |needle: &str| {
                let start = line.visual_text.find(needle).expect("needle present");
                start..start + needle.len()
            };
            let plain = shaper.runs(line, &range_of("本文"));
            assert!(plain.iter().all(|run| run.font.family == body.font.family
                && run.font.fallbacks == body.font.fallbacks
                && run.font.weight == body.font.weight));
            let bold = shaper.runs(line, &range_of("太字"));
            assert!(bold.iter().all(|run| run.font.family == body.font.family
                && run.font.weight == FontWeight::BOLD));
            let code = shaper.runs(line, &range_of("code"));
            assert!(code.iter().all(|run| run.font.family.as_ref() == "ui-monospace"));
            assert!(
                code.iter()
                    .all(|run| run.font.fallbacks == window.text_style().font_fallbacks),
                "monospace runs must keep the window's default fallbacks"
            );
        });
    }

    #[gpui::test]
    fn caret_x_round_trips_with_a_specified_body_font(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, cx| EditorView::new("", "Untitled", cx));

        cx.update(|window, _| {
            let shaper = WindowShaper::new(window, 1.0, &kaisho_body_font(0));
            let source = "# 見出し";
            let line = plain_line(source, true);
            let len = line.visual_text.len();
            for offset in 0..=len {
                if !source.is_char_boundary(offset) {
                    continue;
                }
                let x = shaper.x_for_offset(&line, 0..len, offset);
                assert_eq!(shaper.offset_for_x(&line, 0..len, x), offset, "offset {offset}");
            }
        });
    }
}
