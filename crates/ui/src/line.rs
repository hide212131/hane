#![allow(
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::cast_possible_truncation,
    clippy::redundant_closure_for_method_calls,
    clippy::needless_pass_by_value,
    reason = "line rendering keeps GPUI-facing arguments and run assembly together"
)]

use crate::ink::{InkFrame, band_color, gloss_color, ink_color, soak_alpha, soak_color_on};
use crate::ink_flow::{FlowToken, flow_cap, flow_color};
use crate::input_mode::KeyboardInputMode;
use crate::mermaid::DiagramPaint;
use crate::ranges::partition;
use crate::theme::Theme;
use gpui::{
    Div, FontWeight, HighlightStyle, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    Styled, StyledImage, StyledText, Rgba, div, img, prelude::FluentBuilder, px, relative, rgb, rgba,
};
use hane_document::{Bias, LineId, SourceOffset, SourceRange, TextBuffer};
use hane_editor::Editor;
use hane_markdown::{
    FenceHeightProjection, FrontMatter, FrontMatterHead, FrontMatterSpan, IndexedBlock,
    ListProjection, NodeKind, TableProjection, fence_closes, fence_closing_delimiter,
    fence_delimiter, front_matter_head,
};
use hane_presentation::{
    BlockDisplay, BlockKind, BlockLayout, BlockLine, BlockSurface, BlockTint, BlockWeight,
    BlockWindow, DiagramPlan, InlineDisplay, JoinedParse, LayoutLine, LineContext, LineWrap,
    PlainCodeBlock, PlainHighlightInput, QUOTE_BAR_WIDTH, SyntaxTone, TableCellDisplay, TableRowDisplay, VisualBlock, VisualLine, VisualOffset,
    apply_diagram, block_is_joinable, block_line_context, block_line_span, diagram_display_size,
    expected_disclosures, front_matter_line_disclosure, front_matter_lines, front_matter_row_lines,
    present_block_plain, present_block_with_table_projection, present_front_matter_block,
    trailing_blank_lines,
};
use hane_session::ResourceResolver;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

fn line_owns_cursor(range: SourceRange, cursor: SourceOffset, is_final_line: bool) -> bool {
    range.start <= cursor && (cursor < range.end || (is_final_line && cursor == range.end))
}

/// Disclosure (caret, selection, IME range, or `forced`) that touches
/// `range`, which may be a single physical line's range or a whole block's
/// span. `is_final` mirrors [`line_owns_cursor`]'s own end-of-range tweak:
/// true when `range` reaches the document's end, so a caret resting right
/// after the last character is still owned by it rather than by nothing.
///
/// `forced` is the document-find bar's current match, when its `SourceRange`
/// falls on Markdown markers that are otherwise hidden: forcing the block
/// that owns it open the same way a caret or selection would, rather than
/// adding a second disclosure mechanism, is what lets Next/Previous reveal a
/// match hidden inside a construct like a link destination (Issue #413). It
/// never wins over a real caret/selection/IME disclosure, and never applies
/// to anything but the one forced range, so finding matches never discloses
/// Markdown markers document-wide.
fn range_disclosure(
    editor: &Editor,
    range: SourceRange,
    is_final: bool,
    forced: Option<SourceRange>,
    policy: DisclosurePolicy,
) -> Option<SourceRange> {
    if policy == DisclosurePolicy::Reading || policy.is_plain() {
        return None;
    }
    let selection = editor.selection().range();
    let disclosure = if selection.is_empty() {
        line_owns_cursor(range, selection.start, is_final).then_some(selection)
    } else if selection.intersects(range) {
        Some(SourceRange {
            start: selection.start.max(range.start),
            end: selection.end.min(range.end),
        })
    } else {
        None
    };
    let disclosure = disclosure.or_else(|| {
        forced
            .filter(|forced| forced.intersects(range))
            .map(|forced| SourceRange {
                start: forced.start.max(range.start),
                end: forced.end.min(range.end),
            })
    });
    editor
        .ime()
        .and_then(|ime| {
            ime.current_range
                .intersects(range)
                .then_some(ime.current_range)
        })
        .or(disclosure)
}

/// Lines a joinable block's own span may reach before `presented_block` stops
/// reading and reparsing all of it synchronously on every viewport miss.
///
/// A block is not bounded — a document without a blank line in it is a single
/// paragraph (see [`VisualBlock`] in `hane_presentation`) — so nothing here
/// can assume a joinable block's whole span is cheap to read. This line budget
/// is paired with [`JOIN_SYNC_BYTE_BUDGET`]; both must be satisfied before a
/// full-block parse is allowed on the render path.
pub(crate) const JOIN_SYNC_LINE_BUDGET: usize = 4_096;

/// Source bytes a joinable block may contain before its whole-span parse must
/// move off the render path. This starts at the same 256 KiB bound Hane already
/// uses for incremental Markdown re-synchronization work. The concrete value is
/// a tuning parameter; the invariant is that a block must satisfy both this
/// byte budget and [`JOIN_SYNC_LINE_BUDGET`] before synchronous full parsing.
pub(crate) const JOIN_SYNC_BYTE_BUDGET: usize = 256 * 1024;

/// Whether reading, copying, joining and parsing this whole block is bounded
/// enough for the synchronous render path. The same predicate is used by
/// `EditorView::schedule_joined_parse`: failing either limit must both prevent
/// a synchronous whole-block parse and make the block eligible for a cached
/// background [`JoinedParse`], otherwise a byte-large, low-line-count block
/// could fall between the two policies and never receive shared semantics.
pub(crate) fn block_fits_sync_join_budget(block: &IndexedBlock, span: &Range<usize>) -> bool {
    let bytes = block
        .source_range
        .end
        .0
        .saturating_sub(block.source_range.start.0);
    span.len() <= JOIN_SYNC_LINE_BUDGET && bytes <= JOIN_SYNC_BYTE_BUDGET
}

/// Whether caret, selection, composition and find matches open Markdown
/// markers (`Editing`) or the rendered form is kept closed (`Reading`), or
/// whether nothing is projected at all (`Plain`). It is derived from
/// `EditorView`'s mode and handed to every presentation and
/// disclosure computation, so drawing, cache checks and movement agree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DisclosurePolicy {
    #[default]
    Editing,
    Reading,
    /// Plain-text mode (Issue #737): the source lines are shown verbatim, so
    /// there is nothing to disclose and no structure to collapse.
    Plain,
    /// [`Self::Plain`] with Markdown syntax coloring (Issue #738). The text,
    /// source maps, kinds and heights are exactly those of `Plain`; only the
    /// blocks' `style_runs` differ.
    PlainHighlighted,
}

impl DisclosurePolicy {
    /// Whether the source lines are shown verbatim, colored or not.
    pub(crate) const fn is_plain(self) -> bool {
        matches!(self, Self::Plain | Self::PlainHighlighted)
    }
}

/// Borrowed inputs for one [`presented_block`] call.
pub(crate) struct BlockPresentationRequest<'a> {
    pub(crate) editor: &'a Editor,
    pub(crate) block: &'a IndexedBlock,
    pub(crate) visible: &'a Range<usize>,
    pub(crate) joined: Option<&'a JoinedParse>,
    pub(crate) list_projection: Option<&'a ListProjection>,
    pub(crate) fence_height_projection: Option<&'a FenceHeightProjection>,
    pub(crate) table_projection: Option<&'a TableProjection>,
    pub(crate) forced_disclosure: Option<SourceRange>,
    pub(crate) line_height: f32,
    pub(crate) disclosure_policy: DisclosurePolicy,
}

/// Presents the lines of one indexed Markdown block that reach `visible`.
///
/// A block is not bounded — a document without a blank line in it is a single
/// paragraph — so only the lines inside the visible window are drawn; the rest
/// are counted and stand in as space. For a joinable block (see
/// [`block_is_joinable`]) the source fetched for parsing is the block's whole
/// span, not just `visible`, because CommonMark resolves `**`/`_`/`` ` `` across
/// the whole paragraph and a marker whose other half falls outside what was
/// read cannot be recognized — a fixed window around `visible` would still miss
/// a match that falls further away, and the same construct would render
/// differently depending on scroll position. Which lines are literal code or
/// table syntax is decided in presentation, from the block kind; this crate
/// never inspects the source for fences or pipes.
///
/// `joined`, when given, is a cached whole-span parse for this exact block
/// (see [`JoinedParse`]); it is what lets a block that exceeds either sync
/// budget still resolve a marker pair arbitrarily far apart without this
/// function reading the whole span itself on every call.
///
/// `line_height` is the caller's zoomed row height (`EditorView::line_height`
/// at runtime, or [`DEFAULT_LINE_HEIGHT`] for callers outside a view, such as
/// tests). It seeds every presented line's `estimated_height`, so a block's
/// height scales with zoom before `layout_block` ever measures it.
///
/// `forced_disclosure`, when given, is the document-find bar's current
/// match: see [`range_disclosure`] for why this is threaded alongside the
/// caret/selection/IME disclosures instead of as a second mechanism.
pub(crate) fn presented_block(request: BlockPresentationRequest<'_>) -> Option<VisualBlock> {
    let BlockPresentationRequest {
        editor,
        block,
        visible,
        joined,
        list_projection,
        fence_height_projection,
        table_projection,
        forced_disclosure,
        line_height,
        disclosure_policy,
    } = request;
    if disclosure_policy.is_plain() {
        return presented_block_plain(
            editor,
            block,
            visible,
            line_height,
            disclosure_policy == DisclosurePolicy::PlainHighlighted,
        );
    }
    let document = editor.document();
    let span = block_line_span(document, block)?;
    let render = span.start.max(visible.start)..span.end.min(visible.end).max(span.start);
    if block.kind == NodeKind::FrontMatter {
        return match front_matter_context(editor, block) {
            Some((front_matter, lines)) => presented_front_matter(
                editor,
                block,
                &span,
                render,
                &front_matter,
                lines,
                forced_disclosure,
                disclosure_policy,
                line_height,
            ),
            // The head no longer reads as Front Matter (an index that is about
            // to be replaced): show the source rather than guess a structure.
            None => presented_block_plain(editor, block, visible, line_height, false),
        };
    }
    let ctx = block_context(
        editor,
        block,
        &span,
        &render,
        joined,
        fence_height_projection,
        forced_disclosure,
        disclosure_policy,
    )?;
    let lines = block_lines(editor, &ctx);
    let clipped_fence_lines = clipped_fence_lines(editor, &ctx);
    let table_delimiter_line = table_projection
        .and_then(|projection| projection.delimiter_range)
        .and_then(|range| document.line_for_offset(range.start).ok())
        .map(|line| line.0);
    Some(present_block_with_table_projection(
        block,
        document.revision(),
        &BlockWindow {
            trailing_blank_lines: ctx.trailing_blank_lines,
            span,
            lines: &lines,
            clipped_fence_lines: &clipped_fence_lines,
            zero_height_fence_rows_before: ctx.zero_height_fence_rows_before,
            zero_height_fence_rows_after: ctx.zero_height_fence_rows_after,
            table_delimiter_line,
            render,
            joined,
            block_disclosure: ctx.block_disclosure,
        },
        line_height,
        list_projection,
        table_projection,
    ))
}

/// Front Matter of `block`, read from the document head, with the physical lines
/// it covers. `None` when the head does not hold a complete Front Matter.
fn front_matter_context(
    editor: &Editor,
    block: &IndexedBlock,
) -> Option<(FrontMatter, Range<usize>)> {
    if block.kind != NodeKind::FrontMatter {
        return None;
    }
    let FrontMatterHead::Present(front_matter) = front_matter_head(editor.document(), usize::MAX)
    else {
        return None;
    };
    let lines = front_matter_lines(editor.document(), front_matter.span())?;
    Some((front_matter, lines))
}

/// The range that opens Front Matter's source, or `None` while it stays one
/// summary row: the composition range, a selection, or the caret when it
/// belongs to the block (see [`FrontMatterSpan::is_disclosed_by`]), or the
/// document-find bar's current match when it touches the block. Reading and
/// plain-text modes never open it.
pub(crate) fn front_matter_disclosure(
    editor: &Editor,
    span: FrontMatterSpan,
    forced: Option<SourceRange>,
    policy: DisclosurePolicy,
) -> Option<SourceRange> {
    if policy != DisclosurePolicy::Editing {
        return None;
    }
    let selection = editor.selection().range();
    editor
        .ime()
        .map(|ime| ime.current_range)
        .filter(|range| span.is_disclosed_by(*range))
        .or_else(|| span.is_disclosed_by(selection).then_some(selection))
        .or_else(|| forced.filter(|forced| span.range.intersects(*forced)))
}

#[allow(
    clippy::too_many_arguments,
    reason = "Front Matter presentation threads the same borrowed inputs as a block request"
)]
fn presented_front_matter(
    editor: &Editor,
    block: &IndexedBlock,
    span: &Range<usize>,
    render: Range<usize>,
    front_matter: &FrontMatter,
    lines: Range<usize>,
    forced_disclosure: Option<SourceRange>,
    policy: DisclosurePolicy,
    line_height: f32,
) -> Option<VisualBlock> {
    let document = editor.document();
    let block_disclosure =
        front_matter_disclosure(editor, front_matter.span(), forced_disclosure, policy);
    let rows = front_matter_row_lines(&lines, span, &render, block_disclosure.is_some());
    let block_range = block.source_range;
    let texts = rows
        .iter()
        .map(|line| {
            let range = document.line_range(LineId(*line)).ok()?;
            let range = SourceRange::new(
                range.start.0.max(block_range.start.0),
                range.end.0.min(block_range.end.0),
            );
            Some((*line, range, document.text(range).unwrap_or_default()))
        })
        .collect::<Option<Vec<_>>>()?;
    let block_lines = texts
        .iter()
        .map(|(line, range, text)| BlockLine {
            line: *line,
            range: *range,
            text,
            disclosure: None,
        })
        .collect::<Vec<_>>();
    Some(present_front_matter_block(
        block,
        document.revision(),
        &BlockWindow {
            trailing_blank_lines: 0,
            span: span.clone(),
            lines: &block_lines,
            clipped_fence_lines: &[],
            zero_height_fence_rows_before: 0,
            zero_height_fence_rows_after: 0,
            table_delimiter_line: None,
            render,
            joined: None,
            block_disclosure,
        },
        line_height,
        front_matter,
        lines,
    ))
}

/// Whether a cached presentation of Front Matter still shows what the caret,
/// selection, composition and find match say it should: the same open or closed
/// state, and on every presented line the disclosure a fresh presentation would
/// give it. `span` and `lines` come from the current block index, so the check
/// never reads the metadata itself.
pub(crate) fn front_matter_block_is_current(
    editor: &Editor,
    span: FrontMatterSpan,
    lines: &Range<usize>,
    visual: &VisualBlock,
    forced_disclosure: Option<SourceRange>,
    policy: DisclosurePolicy,
) -> bool {
    let disclosure = front_matter_disclosure(editor, span, forced_disclosure, policy);
    visual.omitted_lines.is_empty() == disclosure.is_some()
        && visual.lines.iter().all(|line| {
            line.disclosure
                == front_matter_line_disclosure(line.line_id as usize, lines, disclosure)
        })
}

/// Plain-text presentation of the lines of `block` that reach `visible`: the
/// source of each physical line verbatim, with no joined parse, list, fence,
/// table or diagram handling and no disclosure.
///
/// With `syntax_highlight` the lines also get `style_runs` (Issue #738), from
/// one parse of the block's content lines. A top-level code block is never
/// parsed: its fence and content lines are classified from its shape alone, so
/// a huge one costs two extra line reads. A block past the synchronous budget
/// is classified from the presented lines only, so its coloring may differ from
/// a whole-block parse; the text is never affected.
fn presented_block_plain(
    editor: &Editor,
    block: &IndexedBlock,
    visible: &Range<usize>,
    line_height: f32,
    syntax_highlight: bool,
) -> Option<VisualBlock> {
    // Front Matter is metadata source: Markdown coloring of a `# comment` or a
    // `---` line there would claim a structure it does not have.
    let syntax_highlight = syntax_highlight && block.kind != NodeKind::FrontMatter;
    let document = editor.document();
    let span = block_line_span(document, block)?;
    let render = span.start.max(visible.start)..span.end.min(visible.end).max(span.start);
    let block_range = block.source_range;
    let rows = render
        .clone()
        .map(|line| {
            let range = document.line_range(LineId(line)).ok()?;
            let range = SourceRange::new(
                range.start.0.max(block_range.start.0),
                range.end.0.min(block_range.end.0),
            );
            Some((line, range, document.text(range).unwrap_or_default()))
        })
        .collect::<Option<Vec<_>>>()?;
    let lines = rows
        .iter()
        .map(|(line, range, text)| BlockLine {
            line: *line,
            range: *range,
            text,
            disclosure: None,
        })
        .collect::<Vec<_>>();
    let content_end = if syntax_highlight {
        span.end
            .saturating_sub(trailing_blank_lines(document, &span))
    } else {
        span.end
    };
    // Every content line of a block within the synchronous budget, so a
    // construct that crosses the presented window still resolves.
    let content_rows = (syntax_highlight
        && block.kind != NodeKind::CodeBlock
        && block_fits_sync_join_budget(block, &span))
    .then(|| {
        (span.start..content_end)
            .map(|line| {
                let range = document.line_range(LineId(line)).ok()?;
                let range = SourceRange::new(
                    range.start.0.max(block_range.start.0),
                    range.end.0.min(block_range.end.0),
                );
                Some((line, range, document.text(range).unwrap_or_default()))
            })
            .collect::<Option<Vec<_>>>()
    })
    .flatten();
    let content_lines = content_rows
        .iter()
        .flatten()
        .map(|(line, range, text)| BlockLine {
            line: *line,
            range: *range,
            text,
            disclosure: None,
        })
        .collect::<Vec<_>>();
    let highlight = if !syntax_highlight {
        None
    } else if block.kind == NodeKind::CodeBlock {
        Some(PlainHighlightInput::Code(plain_code_block(
            editor,
            block,
            &span,
            content_end,
        )))
    } else if content_rows.is_some() {
        Some(PlainHighlightInput::Parse {
            lines: &content_lines,
        })
    } else {
        Some(PlainHighlightInput::Parse { lines: &lines })
    };
    Some(present_block_plain(
        block,
        document.revision(),
        &BlockWindow {
            trailing_blank_lines: 0,
            span,
            lines: &lines,
            clipped_fence_lines: &[],
            zero_height_fence_rows_before: 0,
            zero_height_fence_rows_after: 0,
            table_delimiter_line: None,
            render,
            joined: None,
            block_disclosure: None,
        },
        line_height,
        highlight.as_ref(),
    ))
}

/// Shape of a top-level code block for [`present_block_plain`]: its opening
/// fence line, the line that closes it and where its content ends. Reads at
/// most two lines, whatever the size of the block.
fn plain_code_block(
    editor: &Editor,
    block: &IndexedBlock,
    span: &Range<usize>,
    content_end: usize,
) -> PlainCodeBlock {
    let document = editor.document();
    let block_range = block.source_range;
    let read = |line: usize| -> Option<String> {
        let range = document.line_range(LineId(line)).ok()?;
        let range = SourceRange::new(
            range.start.0.max(block_range.start.0),
            range.end.0.min(block_range.end.0),
        );
        document.text(range).ok()
    };
    let opening_line = span.start.saturating_add(block.leading_content_lines);
    let opening = (opening_line < span.end)
        .then(|| read(opening_line))
        .flatten()
        .and_then(|text| fence_delimiter(&text).map(|delimiter| (opening_line, delimiter)));
    let closing_line = content_end
        .checked_sub(1)
        .filter(|closing| *closing >= span.start && *closing < span.end)
        .filter(|closing| Some(*closing) != opening.map(|(line, _)| line))
        .and_then(|closing| {
            let (_, opening_delimiter) = opening?;
            let closing_delimiter = fence_closing_delimiter(&read(closing)?)?;
            fence_closes(opening_delimiter, closing_delimiter).then_some(closing)
        });
    PlainCodeBlock {
        opening,
        closing_line,
        content_end,
    }
}

/// [`presented_block`], showing the block as a rendered diagram when `diagram`
/// is given.
///
/// A diagram keeps every physical line of the block, so the whole span is
/// presented whatever part of it `request.visible` asks for: a block entered
/// halfway by a scroll still owns the diagram's height and all of its source
/// ranges. When the plan cannot be applied to the presentation (see
/// [`apply_diagram`]) the block stays ordinary source.
pub(crate) fn presented_block_with_diagram(
    request: BlockPresentationRequest<'_>,
    diagram: Option<&DiagramPlan>,
) -> Option<VisualBlock> {
    let Some(plan) = diagram.filter(|_| !request.disclosure_policy.is_plain()) else {
        return presented_block(request);
    };
    let span = block_line_span(request.editor.document(), request.block)?;
    let mut visual = presented_block(BlockPresentationRequest {
        visible: &span,
        ..request
    })?;
    apply_diagram(&mut visual, plan);
    Some(visual)
}

/// Whether a caret, selection, composition or the find bar's current match
/// touches any physical line of `lines`. A rendered diagram gives way to its
/// source for the whole fenced construct as soon as this is true, so a block is
/// never half diagram and half source.
pub(crate) fn lines_are_disclosed(
    editor: &Editor,
    lines: &Range<usize>,
    forced: Option<SourceRange>,
    policy: DisclosurePolicy,
) -> bool {
    if policy == DisclosurePolicy::Reading || policy.is_plain() {
        return false;
    }
    let document = editor.document();
    lines.clone().any(|line| {
        document
            .line_range(LineId(line))
            .ok()
            .is_some_and(|range| disclosure_for_line(editor, line, range, forced, policy).is_some())
    })
}

/// Disclosure `presented_block` would currently assign to each line of
/// `render` in this block, without presenting it.
///
/// Cheap enough to call every frame the caret, selection, IME, or the
/// document-find bar's current match sits inside the block: it groups
/// `render`'s lines the same way `present_block` itself does (see
/// `hane_presentation::disclosure_runs`) and reads no more source than
/// `presented_block` would for the same `render`/`joined` pair, so a
/// cache-currentness check compares like for like instead of drifting from
/// what a fresh presentation would produce for a run joined across physical
/// lines. `forced_disclosure` must be the exact same value the caller fed
/// (or will feed) to `presented_block` for this block,
/// or this comparison drifts from what was actually cached.
pub(crate) fn expected_block_disclosures(
    editor: &Editor,
    block: &IndexedBlock,
    render: &Range<usize>,
    joined: Option<&JoinedParse>,
    forced_disclosure: Option<SourceRange>,
    disclosure_policy: DisclosurePolicy,
) -> Option<Vec<(usize, Option<SourceRange>)>> {
    let document = editor.document();
    let span = block_line_span(document, block)?;
    let ctx = block_context(
        editor,
        block,
        &span,
        render,
        joined,
        None,
        forced_disclosure,
        disclosure_policy,
    )?;
    let lines = block_lines(editor, &ctx);
    Some(expected_disclosures(
        block.kind,
        &BlockWindow {
            trailing_blank_lines: ctx.trailing_blank_lines,
            span,
            lines: &lines,
            clipped_fence_lines: &[],
            zero_height_fence_rows_before: 0,
            zero_height_fence_rows_after: 0,
            table_delimiter_line: None,
            render: render.clone(),
            joined,
            block_disclosure: ctx.block_disclosure,
        },
    ))
}

/// Lines read from `document` to build a [`BlockWindow`] for `block`: the
/// whole block span when it is joinable, satisfies both synchronous budgets,
/// and no cached [`JoinedParse`] already supplies whole-span context — matching
/// exactly when `presented_block` itself reads the whole span rather than just
/// `render` — or `render` alone otherwise.
struct BlockContext {
    trailing_blank_lines: usize,
    context: Range<usize>,
    ranges: Vec<SourceRange>,
    texts: Vec<String>,
    block_disclosure: Option<SourceRange>,
    /// The document-find bar's current-match range, if any, forwarded to
    /// each line's own [`disclosure_for_line`] call (Issue #413). Threaded
    /// alongside `block_disclosure` rather than folded into it, because this
    /// is also needed per-line, not just for the whole-block value fed to
    /// the fence-height projection below.
    forced_disclosure: Option<SourceRange>,
    disclosure_policy: DisclosurePolicy,
    /// A fenced code block's own true opening physical line, its range and
    /// text — read even when `context`/`render` do not reach it — so a
    /// closing-fence candidate anywhere in a large block can be validated
    /// against the real opening delimiter without ever reading the lines
    /// between the two (see `hane_presentation::present_block_with_list_projection`).
    /// `None` for any other block kind, or once this line is already covered
    /// by `context` and would otherwise be read twice.
    opening_fence_line: Option<(usize, SourceRange, String)>,
    /// Fence delimiter rows outside `context` that are needed only to keep
    /// virtualized height stable. These are never joined into normal Markdown
    /// parsing and are not drawn by the current render window.
    clipped_fence_lines: Vec<(usize, SourceRange, String)>,
    zero_height_fence_rows_before: usize,
    zero_height_fence_rows_after: usize,
}

#[allow(
    clippy::too_many_arguments,
    reason = "block context threads the presentation request's borrowed inputs"
)]
fn block_context(
    editor: &Editor,
    block: &IndexedBlock,
    span: &Range<usize>,
    render: &Range<usize>,
    joined: Option<&JoinedParse>,
    fence_height_projection: Option<&FenceHeightProjection>,
    forced_disclosure: Option<SourceRange>,
    disclosure_policy: DisclosurePolicy,
) -> Option<BlockContext> {
    let document = editor.document();
    let joinable = block_is_joinable(block.kind);
    let context = if joinable && joined.is_none() && block_fits_sync_join_budget(block, span) {
        span.clone()
    } else {
        render.clone()
    };
    // Clipped to the block's own source range as a defensive bound: a
    // `RopeBuffer` line and a block both tile the document on the same
    // canonical line endings, so in the ordinary case a line's range already
    // sits inside its owning block's range and this clip changes nothing.
    let block_range = block.source_range;
    let clip_to_block = |line_range: SourceRange| {
        SourceRange::new(
            line_range.start.0.max(block_range.start.0),
            line_range.end.0.min(block_range.end.0),
        )
    };
    let ranges = context
        .clone()
        .map(|line| Some(clip_to_block(document.line_range(LineId(line)).ok()?)))
        .collect::<Option<Vec<_>>>()?;
    let texts = ranges
        .iter()
        .map(|range| document.text(*range).unwrap_or_default())
        .collect::<Vec<_>>();
    // Computed from editor state against the block's whole source range, not
    // from `ranges`/`texts` above, so a joinable block whose `context` is
    // `render` alone (a cached `JoinedParse` or either sync budget exceeded;
    // see the branch above) still reports a caret/selection/IME range that
    // sits on one of its own off-screen physical lines instead of losing it
    // to a reconstruction that only ever saw the visible ones.
    let block_disclosure = range_disclosure(
        editor,
        block.source_range,
        span.end == document.line_count(),
        forced_disclosure,
        disclosure_policy,
    );
    let trailing_blank_lines = trailing_blank_lines(document, span);
    let fenced = block_line_context(block.kind) == LineContext::FencedCode;
    let opening_fence_line_number = fenced
        .then(|| span.start.saturating_add(block.leading_content_lines))
        .filter(|opening| *opening < span.end);
    let opening_fence_line = opening_fence_line_number
        .filter(|opening| !context.contains(opening))
        .and_then(|opening| {
            let range = clip_to_block(document.line_range(LineId(opening)).ok()?);
            let text = document.text(range).unwrap_or_default();
            Some((opening, range, text))
        });
    let content_end = span.end.saturating_sub(trailing_blank_lines);
    let mut clipped_fence_lines = Vec::new();
    if let Some(closing) = fenced
        .then(|| content_end.checked_sub(1))
        .flatten()
        .filter(|closing| *closing >= span.start && *closing < span.end)
        .filter(|closing| Some(*closing) != opening_fence_line_number)
        .filter(|closing| !context.contains(closing))
    {
        let range = clip_to_block(document.line_range(LineId(closing)).ok()?);
        let text = document.text(range).unwrap_or_default();
        clipped_fence_lines.push((closing, range, text));
    }
    let render_start_offset = if render.start <= span.start {
        block_range.start
    } else if render.start >= span.end {
        block_range.end
    } else {
        clip_to_block(document.line_range(LineId(render.start)).ok()?).start
    };
    let render_end_offset = if render.end <= span.start {
        block_range.start
    } else if render.end >= span.end {
        block_range.end
    } else {
        clip_to_block(document.line_range(LineId(render.end)).ok()?).start
    };
    let (zero_height_fence_rows_before, zero_height_fence_rows_after) = if fenced {
        // Top-level fenced blocks already inspect their opening/closing rows
        // directly below. The projection is still retained in BlockIndex for
        // initial HeightIndex seeding, but must not be counted twice here.
        (0, 0)
    } else {
        let block_is_final = span.end == document.line_count();
        fence_height_projection.map_or((0, 0), |projection| {
            (
                projection.inactive_rows_in(
                    block_range,
                    SourceRange::new(block_range.start.0, render_start_offset.0),
                    block_disclosure,
                    block_is_final,
                ),
                projection.inactive_rows_in(
                    block_range,
                    SourceRange::new(render_end_offset.0, block_range.end.0),
                    block_disclosure,
                    block_is_final,
                ),
            )
        })
    };
    Some(BlockContext {
        trailing_blank_lines,
        context,
        ranges,
        texts,
        block_disclosure,
        forced_disclosure,
        disclosure_policy,
        opening_fence_line,
        clipped_fence_lines,
        zero_height_fence_rows_before,
        zero_height_fence_rows_after,
    })
}

fn block_lines<'a>(editor: &Editor, ctx: &'a BlockContext) -> Vec<BlockLine<'a>> {
    let mut lines =
        Vec::with_capacity(ctx.context.len() + usize::from(ctx.opening_fence_line.is_some()));
    if let Some((line, range, text)) = &ctx.opening_fence_line {
        lines.push(BlockLine {
            line: *line,
            range: *range,
            text,
            disclosure: disclosure_for_line(
                editor,
                *line,
                *range,
                ctx.forced_disclosure,
                ctx.disclosure_policy,
            ),
        });
    }
    lines.extend(ctx.context.clone().zip(&ctx.ranges).zip(&ctx.texts).map(
        |((line, range), text)| BlockLine {
            line,
            range: *range,
            text,
            disclosure: disclosure_for_line(
                editor,
                line,
                *range,
                ctx.forced_disclosure,
                ctx.disclosure_policy,
            ),
        },
    ));
    lines.sort_by_key(|line| line.line);
    lines
}

fn clipped_fence_lines<'a>(editor: &Editor, ctx: &'a BlockContext) -> Vec<BlockLine<'a>> {
    ctx.clipped_fence_lines
        .iter()
        .map(|(line, range, text)| BlockLine {
            line: *line,
            range: *range,
            text,
            disclosure: disclosure_for_line(
                editor,
                *line,
                *range,
                ctx.forced_disclosure,
                ctx.disclosure_policy,
            ),
        })
        .collect()
}

/// Source range whose Markdown markers this line discloses: the caret's own
/// position, the part of the selection that falls on the line, the document
/// find bar's forced current-match range, or the IME's marked range, which
/// wins because composing text must stay visible.
pub(crate) fn disclosure_for_line(
    editor: &Editor,
    line: usize,
    range: SourceRange,
    forced: Option<SourceRange>,
    policy: DisclosurePolicy,
) -> Option<SourceRange> {
    range_disclosure(
        editor,
        range,
        line + 1 == editor.document().line_count(),
        forced,
        policy,
    )
}

/// Row height and body font size at 100% zoom, used by tests and by callers
/// that build a [`BlockWindow`] outside `EditorView` (which otherwise scales
/// both by its own zoom level; see `EditorView::line_height` and
/// `EditorView::zoom`).
#[cfg(test)]
pub(crate) const DEFAULT_LINE_HEIGHT: f32 = 26.0;

/// Body text size. Every block size is this scaled by the presentation-supplied
/// [`BlockDisplay::font_scale`] and the caller's zoom level, so the UI never
/// keys sizing off a Markdown kind and the painted glyph size always matches
/// what layout measured it at.
pub(crate) const BODY_FONT_SIZE: f32 = 14.0;

fn font_size_for(display: BlockDisplay, zoom: f32) -> f32 {
    BODY_FONT_SIZE * display.font_scale * zoom
}

pub(crate) fn block_font_size(block: &VisualLine, zoom: f32) -> f32 {
    font_size_for(block.display(), zoom)
}

/// Resolves a presentation background role against the active theme.
fn surface_color(surface: BlockSurface, theme: Theme) -> Option<u32> {
    match surface {
        BlockSurface::Default => None,
        BlockSurface::Code => Some(theme.code_block_background),
        BlockSurface::Table => Some(theme.table_background),
        BlockSurface::Media => Some(theme.media_background),
        BlockSurface::Metadata => Some(theme.table_background),
    }
}

/// Applies a whole-block render policy. Adding a Markdown construct means giving
/// it a `BlockDisplay` in `hane-presentation`; nothing here changes.
fn styled_block(element: Div, display: BlockDisplay, theme: Theme, zoom: f32) -> Div {
    styled_block_with_surface(element, display, theme, zoom, true)
}

/// [`styled_block`], optionally leaving the background surface to the caller.
/// A table row paints its surface itself, bounded to the table grid, instead of
/// across the whole row width.
fn styled_block_with_surface(
    element: Div,
    display: BlockDisplay,
    theme: Theme,
    zoom: f32,
    paint_surface: bool,
) -> Div {
    element
        .text_size(px(font_size_for(display, zoom)))
        .when(display.weight == BlockWeight::Semibold, |element| {
            element.font_weight(FontWeight::SEMIBOLD)
        })
        .when(display.monospace, |element| {
            element.font_family("ui-monospace")
        })
        .when(display.tint == BlockTint::Muted, |element| {
            element.text_color(rgb(theme.quote_foreground))
        })
        .when_some(
            surface_color(display.surface, theme).filter(|_| paint_surface),
            |element, color| element.bg(rgb(color)),
        )
}

/// Container for one Markdown block. The block is the virtualization unit; its
/// children are rows — a whole physical line, or one fragment of a soft-wrapped
/// one — plus the space standing in for the lines clipped outside the viewport.
pub(crate) fn block_element(layout: &BlockLayout, children: impl IntoIterator<Item = Div>) -> Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .child(div().h(px(layout.leading_space)))
        .children(children)
        .child(div().h(px(layout.trailing_space)))
}

/// True when a caret at `visual` renders on this row. A soft break's boundary
/// belongs to the row that starts there, so only a row that ends where its
/// source line ends owns the position past its last character.
fn row_owns_visual(row: &LayoutLine, visual: usize) -> bool {
    row.line_visual_range.start <= visual
        && (visual < row.line_visual_range.end || row.wrap == LineWrap::Hard)
}

const QUOTE_BAR_EDGE_INSET: f32 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct QuoteBarIdentity {
    x_origin: f32,
    depth: usize,
    owner: SourceRange,
}

fn quote_bar_identity(row: &LayoutLine, line: &VisualLine) -> Option<QuoteBarIdentity> {
    let quote = line.quote?;
    Some(QuoteBarIdentity {
        x_origin: row.quote_bar_x_origin?,
        depth: quote.depth,
        owner: quote.owner,
    })
}

fn quote_bar_insets(
    current: Option<QuoteBarIdentity>,
    previous: Option<QuoteBarIdentity>,
    next: Option<QuoteBarIdentity>,
) -> (f32, f32) {
    let continues = |adjacent| current.is_some() && current == adjacent;
    (
        if continues(previous) {
            0.0
        } else {
            QUOTE_BAR_EDGE_INSET
        },
        if continues(next) {
            0.0
        } else {
            QUOTE_BAR_EDGE_INSET
        },
    )
}

fn quote_bar(
    row: &LayoutLine,
    current: Option<QuoteBarIdentity>,
    previous: Option<QuoteBarIdentity>,
    next: Option<QuoteBarIdentity>,
    theme: Theme,
    zoom: f32,
) -> Option<Div> {
    let x = row.quote_bar_x_origin?;
    let (top, bottom) = quote_bar_insets(current, previous, next);
    Some(
        div()
            .absolute()
            .left(px(theme.line_horizontal_padding + x))
            .top(px(top * zoom))
            .bottom(px(bottom * zoom))
            .w(px(QUOTE_BAR_WIDTH * zoom))
            .bg(rgb(theme.quote_foreground)),
    )
}

/// This row's share of `find_matches` (already filtered to intersect the
/// viewport by the caller — see `hane_editor::matches_in_range` — so this
/// only ever walks a handful of candidates, never the whole document's match
/// list) in visual coordinates, plus whichever one is `find_current_match`,
/// if either is on this row at all. Matches that fall entirely on hidden
/// Markdown markup (e.g. a literal search for `**`) have no visual range on
/// any row and are silently dropped here, same as selection/IME; only the
/// current match forces its own row's block disclosure open to try to avoid
/// this (see `range_disclosure`).
fn row_find_match_visuals(
    block: &VisualBlock,
    layout: &BlockLayout,
    row_index: usize,
    find_matches: &[SourceRange],
    find_current_match: Option<SourceRange>,
) -> (Vec<Range<usize>>, Option<Range<usize>>) {
    let mut visuals = Vec::new();
    let mut current_visual = None;
    for m in find_matches {
        let Some(visual_range) = layout.visual_range_on_row(block, row_index, *m) else {
            continue;
        };
        if find_current_match == Some(*m) {
            current_visual = Some(visual_range.clone());
        }
        visuals.push(visual_range);
    }
    (visuals, current_visual)
}

/// Widens `range` outward to grapheme cluster boundaries of `text`, so a
/// combining mark, a variation selector or a ZWJ sequence is never split
/// between two ink levels.
fn expand_to_grapheme_boundaries(text: &str, range: Range<usize>) -> Range<usize> {
    let mut start = range.start.min(text.len());
    let mut end = range.end.min(text.len());
    for (offset, cluster) in text.grapheme_indices(true) {
        if offset >= range.end {
            break;
        }
        let cluster_end = offset + cluster.len();
        if offset < range.start && range.start < cluster_end {
            start = offset;
        }
        if offset < range.end && range.end < cluster_end {
            end = cluster_end;
        }
    }
    start..end
}

/// This row's share of the wet ink ranges in visual coordinates, each with its
/// level. Same shape as [`row_find_match_visuals`]: source ranges are projected
/// per row, and a range that lies on hidden markup has no visual range and is
/// dropped. Every range is widened to grapheme cluster boundaries.
fn row_ink_visuals(
    block: &VisualBlock,
    layout: &BlockLayout,
    row_index: usize,
    ink: &InkFrame,
) -> Vec<(Range<usize>, u8)> {
    if ink.wet.is_empty() {
        return Vec::new();
    }
    let Some(row) = layout.lines.get(row_index) else {
        return Vec::new();
    };
    let Some(line) = block.lines.get(row.line) else {
        return Vec::new();
    };
    // `wet` is sorted and disjoint, so the ranges before this row are skipped
    // with a binary search and the walk stops at the first one past it.
    let first = ink
        .wet
        .partition_point(|(range, _)| range.end.0 <= row.source_range.start.0);
    let mut visuals = Vec::new();
    for (range, level) in &ink.wet[first..] {
        if range.start.0 >= row.source_range.end.0 {
            break;
        }
        let Some(visual) = layout.visual_range_on_row(block, row_index, *range) else {
            continue;
        };
        let widened = expand_to_grapheme_boundaries(&line.visual_text, visual);
        let clamped = widened.start.max(row.line_visual_range.start)
            ..widened.end.min(row.line_visual_range.end);
        if clamped.start < clamped.end {
            visuals.push((clamped, *level));
        }
    }
    visuals
}

/// This row's share of the band in visual coordinates, with its opacity. Same
/// projection as [`row_ink_visuals`]: a band on hidden markup has no visual
/// range, and the range is widened to grapheme cluster boundaries.
fn row_band_visual(
    block: &VisualBlock,
    layout: &BlockLayout,
    row_index: usize,
    ink: &InkFrame,
) -> Option<(Range<usize>, f32)> {
    let (range, opacity) = ink.band.as_ref()?;
    let row = layout.lines.get(row_index)?;
    let line = block.lines.get(row.line)?;
    if range.end.0 <= row.source_range.start.0 || range.start.0 >= row.source_range.end.0 {
        return None;
    }
    let visual = layout.visual_range_on_row(block, row_index, *range)?;
    let widened = expand_to_grapheme_boundaries(&line.visual_text, visual);
    let clamped = widened.start.max(row.line_visual_range.start)
        ..widened.end.min(row.line_visual_range.end);
    (clamped.start < clamped.end).then_some((clamped, *opacity))
}

/// The ranges whose edges split the text: the wet ink plus the band. The band
/// entry carries level 0, so it splits segments without recoloring any text.
fn ink_split_edges(
    ink: &[(Range<usize>, u8)],
    band: Option<&(Range<usize>, f32)>,
) -> Vec<(Range<usize>, u8)> {
    let mut edges = ink.to_vec();
    if let Some((range, _)) = band {
        edges.push((range.clone(), 0));
    }
    edges
}

/// Opacity of the band when it covers the whole of `range`.
fn band_opacity_for(range: &Range<usize>, band: Option<&(Range<usize>, f32)>) -> Option<f32> {
    band.filter(|(band, _)| range.start >= band.start && range.end <= band.end)
        .map(|(_, opacity)| *opacity)
}

/// Lightness difference the `ink_band_background` theme token was derived with.
const STANDARD_BAND_DELTA_L: f32 = 0.03;

/// Background of the band at `opacity`. The standard strength uses the theme
/// token; the other strengths derive their own from the editor background.
fn band_fill(theme: &Theme, params: &crate::ink::InkParams, opacity: f32) -> Rgba {
    let base = if (params.band_delta_l - STANDARD_BAND_DELTA_L).abs() < 1e-6 {
        theme.ink_band_background
    } else {
        band_color(
            theme.editor_background,
            params.band_delta_l,
            theme_is_dark(theme),
        )
    };
    let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
    rgba((base << 8) | alpha)
}

/// Whether a segment may show the band as its background. Selection and
/// find highlights keep their own (a current match implies `find_match`).
fn segment_shows_band(segment: &LineSegment) -> bool {
    !segment.selected && !segment.find_match
}

/// Opacity of the band as a segment background. With the soak on, the band is
/// drawn by the soak layer instead, so segments show none of it.
fn segment_band_opacity(
    segment: &LineSegment,
    band: Option<&(Range<usize>, f32)>,
    params: &crate::ink::InkParams,
) -> Option<f32> {
    band_opacity_for(&segment.visual_range, band)
        .filter(|_| segment_shows_band(segment) && !params.soak_enabled)
}

/// Whether the band lies behind the segment, whichever layer draws it. The
/// inline-code background is held back then, so it does not hide the band.
fn segment_in_band(segment: &LineSegment, band: Option<&(Range<usize>, f32)>) -> bool {
    band_opacity_for(&segment.visual_range, band).is_some() && segment_shows_band(segment)
}

/// Most soak patches one frame draws. Past it, each row folds its patches into
/// one bounding stretch per opacity.
const MAX_SOAK_PATCHES: usize = 256;
/// Blur extent of a soak patch, as a fraction of the row height.
const SOAK_BLUR_FRACTION: f32 = 0.25;
/// How much of the soak's opacity the outer, middle and inner layer have
/// reached once drawn (cumulative coverage).
const SOAK_LAYER_COVERAGE: [f32; 3] = [0.30, 0.65, 1.0];

/// One soft patch of the soak layer: a stretch of a row's visual text and the
/// opacity of the soak behind it.
#[derive(Clone, Debug, PartialEq)]
struct SoakPatch {
    visual: Range<usize>,
    alpha: f32,
}

/// Whether this frame has more ranges than `MAX_SOAK_PATCHES`, so each row
/// folds its patches together. The ranges are what a frame can turn into
/// patches; counting them needs no layout.
fn soak_exceeds_budget(ink: &InkFrame) -> bool {
    ink.wet.len() + usize::from(ink.band.is_some()) > MAX_SOAK_PATCHES
}

/// The soak patches of one row: every stretch with a different wetness or band
/// coverage gets the opacity [`soak_alpha`] gives it, and neighbors with the
/// same opacity are joined. The band's share stays off `excluded` stretches
/// (selection and find matches), like the segment band does. A stretch that is
/// dry and outside the band gets no patch.
fn row_soak_patches(
    ink: &[(Range<usize>, u8)],
    band: Option<&(Range<usize>, f32)>,
    excluded: &[Range<usize>],
    params: &crate::ink::InkParams,
    dark: bool,
) -> Vec<SoakPatch> {
    let mut cuts = Vec::new();
    for (range, _) in ink {
        cuts.push(range.start);
        cuts.push(range.end);
    }
    if let Some((range, _)) = band {
        cuts.push(range.start);
        cuts.push(range.end);
        for range in excluded {
            cuts.push(range.start);
            cuts.push(range.end);
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut patches: Vec<SoakPatch> = Vec::new();
    for pair in cuts.windows(2) {
        let interval = pair[0]..pair[1];
        let band_opacity = band_opacity_for(&interval, band)
            .filter(|_| {
                !excluded
                    .iter()
                    .any(|range| interval.start < range.end && range.start < interval.end)
            })
            .unwrap_or(0.0);
        let alpha = soak_alpha(
            ink_level_for(&interval, ink),
            band_opacity,
            params.strength,
            dark,
        );
        if alpha <= 0.0 {
            continue;
        }
        match patches.last_mut() {
            Some(last) if last.visual.end == interval.start && (last.alpha - alpha).abs() < 1e-6 => {
                last.visual.end = interval.end;
            }
            _ => patches.push(SoakPatch {
                visual: interval,
                alpha,
            }),
        }
    }
    patches
}

/// Folds a row's patches into one patch over their bounding stretch, at the
/// strongest opacity among them. One patch per row cannot overlap another, so
/// the composite never passes the caps `soak_alpha` keeps each patch within.
fn coalesce_soak_patches(patches: Vec<SoakPatch>) -> Vec<SoakPatch> {
    let mut iter = patches.into_iter();
    let Some(first) = iter.next() else {
        return Vec::new();
    };
    let folded = iter.fold(first, |acc, patch| SoakPatch {
        visual: acc.visual.start.min(patch.visual.start)..acc.visual.end.max(patch.visual.end),
        alpha: acc.alpha.max(patch.alpha),
    });
    vec![folded]
}

/// Opacities of the three stacked layers that soften a patch's edge, outermost
/// first. Painted one over another they add up to `alpha` in the middle.
fn soak_layer_alphas(alpha: f32) -> [f32; 3] {
    let mut previous = 0.0;
    SOAK_LAYER_COVERAGE.map(|share| {
        let covered = alpha * share;
        let layer = (covered - previous) / (1.0 - previous);
        previous = covered;
        layer
    })
}

/// The layers of one patch between `x0` and `x1` (row-local, before the
/// horizontal padding). Each layer is a pill, narrower and shorter than the one
/// below, so the edge fades over [`SOAK_BLUR_FRACTION`] of the row height. All
/// of it stays inside the row vertically.
fn soak_patch_divs(
    alpha: f32,
    x0: f32,
    x1: f32,
    row_height: f32,
    padding: f32,
    color: u32,
) -> Vec<Div> {
    let step = row_height * SOAK_BLUR_FRACTION / 3.0;
    soak_layer_alphas(alpha)
        .into_iter()
        .enumerate()
        .map(|(index, layer)| {
            let outset = step * (2 - index) as f32;
            let inset = step * (index as f32 + 0.5);
            let height = (row_height - 2.0 * inset).max(1.0);
            let width = (x1 - x0) + 2.0 * outset;
            let alpha8 = (layer.clamp(0.0, 1.0) * 255.0).round() as u32;
            div()
                .absolute()
                .left(px(padding + x0 - outset))
                .top(px(inset))
                .w(px(width))
                .h(px(height))
                .rounded(px(height / 2.0))
                .bg(rgba((color << 8) | alpha8))
        })
        .collect()
}

/// The wettest ink level covering the whole of `range`, or 0.
fn ink_level_for(range: &Range<usize>, ink: &[(Range<usize>, u8)]) -> u8 {
    ink.iter()
        .filter(|(wet, _)| range.start >= wet.start && range.end <= wet.end)
        .map(|(_, level)| *level)
        .max()
        .unwrap_or(0)
}

/// Whether the theme is a dark one. `Theme` carries no such flag, so it is read
/// from the editor background: OKLab lightness below 0.5 (for a gray, the cube
/// root of its linear luminance) is dark.
fn theme_is_dark(theme: &Theme) -> bool {
    let linear = |shift: u32| {
        let value = f64::from((theme.editor_background >> shift) & 0xff) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(16) + 0.7152 * linear(8) + 0.0722 * linear(0);
    luminance.cbrt() < 0.5
}

/// The single place that decides a segment's text color beyond the renderer's
/// default, or `None` when the segment keeps the color it already has. A
/// document-find match and the IME composition are never recolored. The base is
/// the color the segment would otherwise be painted in, in the renderer's own
/// priority order (link > syntax tone > quote > foreground). Then, in order:
/// wet ink (`level >= 1`) moves the lightness, and the wet gloss tints plain
/// and quote text only. Dry text goes through `dry_text_color`.
fn segment_text_color(
    segment: &LineSegment,
    level: u8,
    display: BlockDisplay,
    theme: &Theme,
    params: &crate::ink::InkParams,
) -> Option<u32> {
    if segment.find_match || segment.marked {
        return None;
    }
    let (base, token) = segment_base(segment, display, theme);
    let glossable = token.is_some();
    if level == 0 {
        let color = dry_text_color(base);
        return (color != base).then_some(color);
    }
    let inked = ink_color(base, level, params.delta_l, theme_is_dark(theme));
    Some(if glossable {
        gloss_color(inked, level, params.gloss_chroma)
    } else {
        inked
    })
}

/// Hook for the color of dry text. It leaves the color unchanged: the ink flow
/// recolors stretches inside a segment, so it goes through
/// [`segment_flow_colors`] instead.
fn dry_text_color(base: u32) -> u32 {
    base
}

/// The color a segment would be painted in, in the renderer's own priority order
/// (link > syntax tone > quote > foreground), and the flow token when that color
/// is plain text or a quote (so the gloss and the ink flow may touch it).
fn segment_base(
    segment: &LineSegment,
    display: BlockDisplay,
    theme: &Theme,
) -> (u32, Option<FlowToken>) {
    if segment.display.link_color {
        (link_text_color(*theme, segment.link_hover), None)
    } else if let Some(tone) = segment_syntax_tone(segment) {
        (syntax_tone_color(theme, tone), None)
    } else if display.tint == BlockTint::Muted {
        (theme.quote_foreground, Some(FlowToken::Quote))
    } else {
        (theme.foreground, Some(FlowToken::Foreground))
    }
}

/// This row's ink flow in visual coordinates: `(range, thousandths of lightness)`
/// for every stretch of body text that has a flow. The flow is computed from the
/// source line's graphemes (so disclosure and display mode do not move it) and
/// projected onto the row like [`row_ink_visuals`]; a grapheme on hidden markup
/// has no visual range and is dropped. Headings, tables, code and everything
/// that is not plain body text have none.
fn row_flow_runs(
    editor: &Editor,
    block: &VisualBlock,
    layout: &BlockLayout,
    row_index: usize,
    ink: &InkFrame,
) -> Vec<(Range<usize>, u8)> {
    if !ink.params.flow {
        return Vec::new();
    }
    let Some(row) = layout.lines.get(row_index) else {
        return Vec::new();
    };
    let Some(line) = block.lines.get(row.line) else {
        return Vec::new();
    };
    if !matches!(
        line.kind,
        BlockKind::Paragraph | BlockKind::Quote | BlockKind::ListItem
    ) {
        return Vec::new();
    }
    let Ok(source) = editor.document().text(line.source_range) else {
        return Vec::new();
    };
    let origin = line.source_range.start.0;
    let mut runs: Vec<(Range<usize>, u8)> = Vec::new();
    for grapheme in ink.flow.graphemes(&source).iter() {
        if grapheme.milli == 0 {
            continue;
        }
        let start = origin + grapheme.range.start;
        let end = origin + grapheme.range.end;
        if end <= row.source_range.start.0 || start >= row.source_range.end.0 {
            continue;
        }
        let Some(visual) = layout.visual_range_on_row(block, row_index, SourceRange::new(start, end))
        else {
            continue;
        };
        match runs.last_mut() {
            Some((last, milli)) if *milli == grapheme.milli && last.end == visual.start => {
                last.end = visual.end;
            }
            _ => runs.push((visual, grapheme.milli)),
        }
    }
    runs
}

/// The ink flow of one segment: colors for stretches of its text, as
/// `(range within `text`, color)`. Empty (the segment keeps one color) unless the
/// segment is dry plain or quote text that is not selected, a find match, the IME
/// composition or monospace. Each shift is held to the token's contrast cap
/// ([`flow_cap`]), and a token with cap 0 gets none.
fn segment_flow_colors(
    segment: &LineSegment,
    level: u8,
    display: BlockDisplay,
    theme: &Theme,
    params: &crate::ink::InkParams,
    flow_runs: &[(Range<usize>, u8)],
    text: &str,
) -> Vec<(Range<usize>, u32)> {
    if !params.flow
        || level != 0
        || flow_runs.is_empty()
        || segment.find_match
        || segment.marked
        || segment.selected
        || segment.display.monospace
    {
        return Vec::new();
    }
    let (base, Some(token)) = segment_base(segment, display, theme) else {
        return Vec::new();
    };
    let dark = theme_is_dark(theme);
    let cap = flow_cap(token, dark);
    if cap == 0 {
        return Vec::new();
    }
    let visual = &segment.visual_range;
    let first = flow_runs.partition_point(|(range, _)| range.end <= visual.start);
    let mut colors = Vec::new();
    for (range, milli) in &flow_runs[first..] {
        if range.start >= visual.end {
            break;
        }
        let start = range.start.max(visual.start) - visual.start;
        let end = range.end.min(visual.end) - visual.start;
        let milli = (*milli).min(cap);
        if start >= end
            || milli == 0
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        colors.push((start..end, flow_color(base, milli, dark)));
    }
    colors
}

/// One row of a block: the text that fits on it, with the caret, selection and
/// IME underline that fall inside it.
///
/// Rows, not source lines, are what is painted. Which stretch of the line's
/// visual text this row holds, and which source bytes it stands for, are the
/// layout's answers; this only applies them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn row_element(
    editor: &Editor,
    block: &VisualBlock,
    layout: &BlockLayout,
    row_index: usize,
    shaper: &dyn hane_presentation::LineShaper,
    theme: Theme,
    zoom: f32,
    resolver: &ResourceResolver,
    caret_input_mode: Option<KeyboardInputMode>,
    show_caret: bool,
    find_matches: &[SourceRange],
    find_current_match: Option<SourceRange>,
    link_hover: Option<SourceRange>,
    diagram: Option<&DiagramPaint>,
    ink: &InkFrame,
) -> Div {
    let row = &layout.lines[row_index];
    let line = &block.lines[row.line];
    let display = line.display();
    if line.kind == BlockKind::Diagram {
        // The rendered diagram stands in for the whole fenced construct. The
        // row's height was decided by presentation from the same display size.
        return styled_block(
            div()
                .relative()
                .h(px(row.height))
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .px(px(theme.line_horizontal_padding)),
            display,
            theme,
            zoom,
        )
        .when_some(diagram, |element, paint| {
            let (width, height) = diagram_display_size(paint.natural, layout.width, zoom);
            element.child(
                img(paint.image.clone())
                    .w(px(width))
                    .h(px(height))
                    .object_fit(ObjectFit::Contain),
            )
        });
    }
    let current_quote_bar = quote_bar_identity(row, line);
    let previous_quote_bar = row_index
        .checked_sub(1)
        .and_then(|index| layout.lines.get(index))
        .and_then(|adjacent| {
            block
                .lines
                .get(adjacent.line)
                .and_then(|line| quote_bar_identity(adjacent, line))
        });
    let next_quote_bar = layout.lines.get(row_index + 1).and_then(|adjacent| {
        block
            .lines
            .get(adjacent.line)
            .and_then(|line| quote_bar_identity(adjacent, line))
    });
    if let Some(image) = &line.image {
        let resolved = resolver.resolve(&image.destination);
        let media_padding = theme.line_horizontal_padding * zoom;
        let image_max_width = (640.0 * zoom).min(row.effective_width.max(1.0));
        let image_inner_height = (row.height - 32.0 * zoom).max(1.0);
        return styled_block(
            div()
                .relative()
                .h(px(row.height))
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .pl(px(media_padding + row.body_x_origin))
                .pr(px(media_padding)),
            display,
            theme,
            zoom,
        )
        .children(quote_bar(
            row,
            current_quote_bar,
            previous_quote_bar,
            next_quote_bar,
            theme,
            zoom,
        ))
        .child(
            img(resolved)
                .max_w(px(image_max_width))
                .h(px(image_inner_height))
                .object_fit(ObjectFit::Contain),
        )
        .child(
            div()
                .text_size(px(12.0 * zoom))
                .text_color(rgb(theme.quote_foreground))
                .child(image.alt.clone()),
        );
    }

    if line.rule_body_is_collapsed() {
        return styled_block(
            div()
                .relative()
                .h(px(row.height))
                .w_full()
                .flex()
                .items_center()
                .pl(px(theme.line_horizontal_padding + row.text_x_origin))
                .pr(px(theme.line_horizontal_padding))
                .children(quote_bar(
                    row,
                    current_quote_bar,
                    previous_quote_bar,
                    next_quote_bar,
                    theme,
                    zoom,
                ))
                .child(div().flex_none().child(line.visual_text.clone()))
                .children(body_gap_element(row))
                .child(
                    div()
                        .h(px(1.0 * zoom))
                        .flex_1()
                        .bg(rgb(theme.quote_foreground)),
                ),
            display,
            theme,
            zoom,
        );
    }

    if let Some(table) = &line.table_row
        && !row.table_cells.is_empty()
    {
        return table_row_element(
            editor,
            block,
            line,
            row,
            table,
            layout,
            row_index,
            shaper,
            display,
            theme,
            zoom,
            caret_input_mode,
            show_caret,
            find_matches,
            find_current_match,
            link_hover,
            ink,
        );
    }

    // A disclosed table row deliberately keeps its shortened/raw Markdown
    // presentation rather than becoming an inactive table row. Layout still
    // gives it the formal cell geometry, so caret, selection and IME painting
    // must use the same cell renderer to stay on those shared boundaries.
    //
    // `line.table_header` (not a fresh lookup into `block.table_projection`)
    // is the header signal here: it is set from the same header detection the
    // rest of presentation already relies on (see `shape.rs`'s `runs`), which
    // falls back to a locally scanned delimiter line when the block has no
    // formal table projection yet. A projection-only lookup would leave a
    // disclosed header row's tint painted as blank as soon as it renders from
    // a quick, not-yet-formal index.
    if line.table_row.is_none() && !row.table_cells.is_empty() {
        let table = TableRowDisplay {
            header: line.table_header,
            column_count: row
                .table_cells
                .iter()
                .map(|cell| cell.column.saturating_add(1))
                .max()
                .unwrap_or(0),
            cells: row
                .table_cells
                .iter()
                .map(|cell| TableCellDisplay {
                    column: cell.column,
                    source_range: cell.source_range,
                    visual_range: hane_presentation::VisualRange::new(
                        cell.visual_range.start,
                        cell.visual_range.end,
                    ),
                    alignment: cell.alignment,
                })
                .collect(),
        };
        return table_row_element(
            editor,
            block,
            line,
            row,
            &table,
            layout,
            row_index,
            shaper,
            display,
            theme,
            zoom,
            caret_input_mode,
            show_caret,
            find_matches,
            find_current_match,
            link_hover,
            ink,
        );
    }

    let cursor = editor.selection().active;
    let is_final_line = row.line_id as usize + 1 == editor.document().line_count();
    let visual_cursor = if show_caret && line_owns_cursor(line.source_range, cursor, is_final_line)
    {
        line.source_map
            .source_to_visual(cursor, Bias::After)
            .map(|candidate| candidate.visual_offset)
            .or_else(|| (cursor == line.source_range.start).then_some(VisualOffset(0)))
            .filter(|visual| row_owns_visual(row, visual.0))
    } else {
        None
    };
    let selected_visual = layout.visual_range_on_row(block, row_index, editor.selection().range());
    let marked_visual = editor
        .ime()
        .and_then(|ime| layout.visual_range_on_row(block, row_index, ime.marked_range));
    let (match_visuals, current_match_visual) =
        row_find_match_visuals(block, layout, row_index, find_matches, find_current_match);
    let hover_visuals = link_hover_visuals(line, link_hover);
    let ink_visuals = row_ink_visuals(block, layout, row_index, ink);
    let flow_runs = row_flow_runs(editor, block, layout, row_index, ink);
    let band_visual = row_band_visual(block, layout, row_index, ink);
    let ink_edges = ink_split_edges(&ink_visuals, band_visual.as_ref());
    // The soak layer: soft patches under the first segment. With it on, the
    // band is one of these patches rather than a segment background.
    let soak_layer = if ink.params.soak_enabled {
        let dark = theme_is_dark(&theme);
        let mut excluded: Vec<Range<usize>> = match_visuals.clone();
        excluded.extend(current_match_visual.clone());
        excluded.extend(selected_visual.clone());
        let mut patches =
            row_soak_patches(&ink_visuals, band_visual.as_ref(), &excluded, &ink.params, dark);
        if soak_exceeds_budget(ink) {
            patches = coalesce_soak_patches(patches);
        }
        let (light_depth, dark_depth) = ink.params.strength.soak_depth();
        let color = soak_color_on(
            theme.editor_background,
            if dark { dark_depth } else { light_depth },
            dark,
            ink.params.paper,
        );
        patches
            .iter()
            .flat_map(|patch| {
                layout
                    .visual_spans_on_row(block, row_index, patch.visual.clone(), shaper)
                    .into_iter()
                    .flat_map(|span| {
                        soak_patch_divs(
                            patch.alpha,
                            span.x0,
                            span.x1,
                            row.height,
                            theme.line_horizontal_padding,
                            color,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let segments = line_segments_with_ink(
        row.line_visual_range.clone(),
        visual_cursor.map(|offset| offset.0),
        selected_visual,
        marked_visual,
        FindHighlight {
            matches: &match_visuals,
            current: current_match_visual,
        },
        &line.style_runs,
        row.body_visual_start,
        &link_boundary_visuals(line),
        &hover_visuals,
        &ink_edges,
    );
    let body_gap_segment = body_gap_segment(row, &segments);
    let mut elements = Vec::with_capacity(segments.len() * 2 + 1);
    for (segment_index, segment) in segments.iter().enumerate() {
        if body_gap_segment == Some(segment_index) {
            elements.push(div().flex_none().w(px(row.body_gap)).into_any_element());
        }
        if segment.cursor_before {
            elements.push(cursor_overlay(theme, caret_input_mode).into_any_element());
        }
        if !segment.visual_range.is_empty() {
            let band_opacity = segment_band_opacity(
                segment,
                band_visual.as_ref(),
                &ink.params,
            );
            let segment_level = ink_level_for(&segment.visual_range, &ink_visuals);
            let segment_text = &line.visual_text[segment.visual_range.clone()];
            let flow_colors = segment_flow_colors(
                segment,
                segment_level,
                display,
                &theme,
                &ink.params,
                &flow_runs,
                segment_text,
            );
            elements.push(
                div()
                    // Selection wins outright over a match highlight when
                    // both cover the same stretch (e.g. the query was seeded
                    // from a selected occurrence): the document's own
                    // selection state must stay visible, not be papered over
                    // by find's highlight (Issue #413).
                    .when(segment.selected, |element| {
                        element.bg(rgb(theme.selection_background))
                    })
                    .when(!segment.selected && segment.find_current_match, |element| {
                        element.bg(rgb(theme.find_current_match_background))
                    })
                    .when(
                        !segment.selected && !segment.find_current_match && segment.find_match,
                        |element| element.bg(rgb(theme.find_match_background)),
                    )
                    // Lowest background priority: the drying-ink band.
                    .when_some(band_opacity, |element, opacity| {
                        element.bg(band_fill(&theme, &ink.params, opacity))
                    })
                    .when(segment.marked || segment.display.underline, |element| {
                        element.underline()
                    })
                    .when(segment.display.bold, |element| {
                        element.font_weight(FontWeight::BOLD)
                    })
                    .when(segment.display.italic, |element| element.italic())
                    .when(segment.display.strikethrough, |element| {
                        element.line_through()
                    })
                    .when(segment.display.monospace, |element| {
                        element.font_family("ui-monospace")
                    })
                    // `text_bg` paints above `bg`, so inside the band it would
                    // hide the band.
                    .when(
                        segment_shows_code_background(segment)
                            && !segment_in_band(segment, band_visual.as_ref()),
                        |element| element.text_bg(rgb(theme.code_background)),
                    )
                    // Before the link color, so a link (hover included) wins if
                    // both are ever set on one stretch.
                    .when_some(segment_syntax_tone(segment), |element, tone| {
                        element.text_color(rgb(syntax_tone_color(&theme, tone)))
                    })
                    .when(segment.display.link_color, |element| {
                        element.text_color(rgb(link_text_color(theme, segment.link_hover)))
                    })
                    // Last, so wet ink overrides the final color of the stretch.
                    .when_some(
                        segment_text_color(
                            segment,
                            segment_level,
                            display,
                            &theme,
                            &ink.params,
                        ),
                        |element, color| element.text_color(rgb(color)),
                    )
                    // The ink flow recolors stretches of the text only, so the
                    // segment, its layout and its caret stay as they are.
                    .child(if flow_colors.is_empty() {
                        segment_text.to_owned().into_any_element()
                    } else {
                        StyledText::new(segment_text.to_owned())
                            .with_highlights(flow_colors.into_iter().map(|(range, color)| {
                                (
                                    range,
                                    HighlightStyle {
                                        color: Some(rgb(color).into()),
                                        ..HighlightStyle::default()
                                    },
                                )
                            }))
                            .into_any_element()
                    })
                    .into_any_element(),
            );
        }
    }
    if body_gap_segment == Some(segments.len()) {
        elements.push(div().flex_none().w(px(row.body_gap)).into_any_element());
    }
    if visual_cursor == Some(VisualOffset(row.line_visual_range.end)) {
        elements.push(cursor_overlay(theme, caret_input_mode).into_any_element());
    }

    styled_block(
        div()
            .relative()
            .h(px(row.height))
            .w_full()
            .flex()
            .items_center()
            // The row already holds exactly what fits: any further wrapping here
            // would put text where no layout row accounts for it.
            .whitespace_nowrap()
            // A collapsed Front Matter summary never wraps; what does not fit
            // the column is clipped at its edge.
            .when(line.kind == BlockKind::FrontMatter, |element| {
                element.overflow_hidden()
            })
            .pl(px(theme.line_horizontal_padding + row.text_x_origin))
            .pr(px(theme.line_horizontal_padding)),
        display,
        theme,
        zoom,
    )
    // First child, so the soak paints under every segment.
    .children(soak_layer)
    .children(quote_bar(
        row,
        current_quote_bar,
        previous_quote_bar,
        next_quote_bar,
        theme,
        zoom,
    ))
    .children(elements)
}

/// Left edge and width of a table row's grid: from the first cell's left border
/// through the last cell's right edge, in the cells' own (layout) coordinates.
fn table_grid_bounds(cells: &[hane_presentation::TableCellLayout]) -> Option<(f32, f32)> {
    let first = cells.first()?;
    let last = cells.last()?;
    Some((first.x, last.x + last.width - first.x))
}

#[allow(clippy::too_many_arguments)]
fn table_row_element(
    editor: &Editor,
    block: &VisualBlock,
    line: &VisualLine,
    row: &LayoutLine,
    table: &hane_presentation::TableRowDisplay,
    layout: &BlockLayout,
    row_index: usize,
    shaper: &dyn hane_presentation::LineShaper,
    display: BlockDisplay,
    theme: Theme,
    zoom: f32,
    caret_input_mode: Option<KeyboardInputMode>,
    show_caret: bool,
    find_matches: &[SourceRange],
    find_current_match: Option<SourceRange>,
    link_hover: Option<SourceRange>,
    ink: &InkFrame,
) -> Div {
    let ink_visuals = row_ink_visuals(block, layout, row_index, ink);
    let band_visual = row_band_visual(block, layout, row_index, ink);
    let hover_visuals = link_hover_visuals(line, link_hover);
    let all_link_visuals = link_boundary_visuals(line);
    let selection = editor.selection().range();
    let selected_visual = layout.visual_range_on_row(block, row_index, selection);
    let marked_visual = editor
        .ime()
        .and_then(|ime| layout.visual_range_on_row(block, row_index, ime.marked_range));
    let (match_visuals, current_match_visual) =
        row_find_match_visuals(block, layout, row_index, find_matches, find_current_match);
    let cursor_geometry = show_caret
        .then(|| layout.point_for_source(block, editor.selection().active, shaper))
        .flatten()
        .filter(|point| point.row == row_index)
        .map(|point| {
            (
                point.x,
                point.y - layout.leading_space - row.y,
                point.height,
            )
        });
    let mut elements = Vec::with_capacity(row.table_cells.len() * 2 + 2);
    let editing = line.table_row.is_none();
    let grid_bounds = table_grid_bounds(&row.table_cells);
    if let Some(color) = surface_color(display.surface, theme)
        && let Some((grid_left, grid_width)) = grid_bounds
    {
        // The table body background covers only the grid, so it never extends
        // into the row's left/right margins outside the table.
        elements.push(
            div()
                .absolute()
                .left(px(theme.line_horizontal_padding + grid_left))
                .top(px(0.0))
                .w(px(grid_width))
                .h(px(row.height))
                .bg(rgb(color))
                .debug_selector({
                    let selector = format!("table-body-background-{}", line.line_id);
                    move || selector.clone()
                }),
        );
    }
    if table.header && let Some((grid_left, grid_width)) = grid_bounds {
        // Bounded to the grid (first column's left border through the last
        // column's right border) so the header tint never bleeds into the
        // row's left/right margins outside the table.
        elements.push(
            div()
                .absolute()
                .left(px(theme.line_horizontal_padding + grid_left))
                .top(px(0.0))
                .w(px(grid_width))
                .h(px(row.height))
                .bg(rgb(theme.table_header_background))
                .debug_selector({
                    let selector = format!("table-header-background-{}", line.line_id);
                    move || selector.clone()
                }),
        );
    }
    for cell_layout in &row.table_cells {
        let Some(_cell) = table
            .cells
            .iter()
            .find(|cell| cell.column == cell_layout.column)
        else {
            continue;
        };
        if editing {
            elements.push(
                div()
                    .absolute()
                    .left(px(theme.line_horizontal_padding + cell_layout.x))
                    .top(px(0.0))
                    .h(px(row.height))
                    .flex()
                    .items_center()
                    .child("|"),
            );
        }
        let cell_range = cell_layout.visual_range.clone();
        let cell_selected = clip_visual_range(selected_visual.as_ref(), cell_range.clone());
        let cell_marked = clip_visual_range(marked_visual.as_ref(), cell_range.clone());
        let cell_matches = clip_visual_ranges(&match_visuals, cell_range.clone());
        let cell_current_match =
            clip_visual_range(current_match_visual.as_ref(), cell_range.clone());
        let cell_elements = cell_layout
            .fragments
            .iter()
            .enumerate()
            .flat_map(|(fragment_index, fragment)| {
                let fragment_range = fragment.visual_range.clone();
                let fragment_selected =
                    clip_visual_range(cell_selected.as_ref(), fragment_range.clone());
                let fragment_marked =
                    clip_visual_range(cell_marked.as_ref(), fragment_range.clone());
                let fragment_matches = clip_visual_ranges(&cell_matches, fragment_range.clone());
                let fragment_current_match =
                    clip_visual_range(cell_current_match.as_ref(), fragment_range.clone());
                // Only a stretch the formal projection marked as a link, a
                // strikethrough or a code span needs the per-segment path;
                // everything else keeps the single-text fast path.
                let fragment_ink = clip_ink_visuals(&ink_visuals, fragment_range.clone());
                let fragment_band = band_visual.as_ref().and_then(|(range, opacity)| {
                    clip_visual_range(Some(range), fragment_range.clone())
                        .map(|clipped| (clipped, *opacity))
                });
                let fragment_has_link =
                    table_fragment_needs_segments(&line.style_runs, &fragment_range)
                        || !fragment_ink.is_empty()
                        || fragment_band.is_some();
                let fragment_hover = clip_visual_ranges(&hover_visuals, fragment_range.clone());
                let fragment_links = clip_visual_ranges(&all_link_visuals, fragment_range.clone());
                if fragment_selected.is_none()
                    && fragment_marked.is_none()
                    && fragment_matches.is_empty()
                    && !fragment_has_link
                {
                    let text = line.visual_text[fragment_range].to_owned();
                    let text_element = div()
                        .absolute()
                        .left(px(fragment.text_x - cell_layout.x))
                        .top(px(fragment.y))
                        .h(px(fragment.height))
                        .flex()
                        .items_center()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .when(table.header, |element| {
                            element.font_weight(FontWeight::SEMIBOLD)
                        })
                        .debug_selector({
                            // Table rows can have a hidden delimiter before them, so the
                            // layout row index is not their physical source-line index. Keep
                            // this selector keyed by the physical line just like the row
                            // selector above.
                            let selector = format!(
                                "table-cell-text-{}-{}-{}-{}",
                                line.line_id, line.line_id, cell_layout.column, fragment_index
                            );
                            move || selector.clone()
                        })
                        .child(text);
                    vec![text_element]
                } else {
                    line_segments_with_ink(
                        fragment_range.clone(),
                        None,
                        fragment_selected,
                        fragment_marked,
                        FindHighlight {
                            matches: &fragment_matches,
                            current: fragment_current_match,
                        },
                        &line.style_runs,
                        None,
                        &fragment_links,
                        &fragment_hover,
                        &ink_split_edges(&fragment_ink, fragment_band.as_ref()),
                    )
                    .into_iter()
                    .filter(|segment| !segment.visual_range.is_empty())
                    .map(|segment| {
                        let band_opacity =
                            band_opacity_for(&segment.visual_range, fragment_band.as_ref())
                                .filter(|_| segment_shows_band(&segment));
                        let x = fragment.text_x - cell_layout.x
                            + shaper.x_for_offset(
                                line,
                                fragment_range.clone(),
                                segment.visual_range.start,
                            );
                        div()
                            .absolute()
                            .left(px(x))
                            .top(px(fragment.y))
                            .h(px(fragment.height))
                            .flex()
                            .items_center()
                            .whitespace_nowrap()
                            .when(segment.selected, |element| {
                                element.bg(rgb(theme.selection_background))
                            })
                            .when(!segment.selected && segment.find_current_match, |element| {
                                element.bg(rgb(theme.find_current_match_background))
                            })
                            .when(
                                !segment.selected
                                    && !segment.find_current_match
                                    && segment.find_match,
                                |element| element.bg(rgb(theme.find_match_background)),
                            )
                            .when_some(band_opacity, |element, opacity| {
                                element.bg(band_fill(&theme, &ink.params, opacity))
                            })
                            .when(segment.marked || segment.display.underline, |element| {
                                element.underline()
                            })
                            .when(table.header, |element| {
                                element.font_weight(FontWeight::SEMIBOLD)
                            })
                            .when(segment.display.bold, |element| {
                                element.font_weight(FontWeight::BOLD)
                            })
                            .when(segment.display.italic, |element| element.italic())
                            .when(segment.display.strikethrough, |element| {
                                element.line_through()
                            })
                            .when(segment.display.monospace, |element| {
                                element.font_family("ui-monospace")
                            })
                            .when(
                                segment_shows_code_background(&segment) && band_opacity.is_none(),
                                |element| element.text_bg(rgb(theme.code_background)),
                            )
                            .when(segment.display.link_color, |element| {
                                let selector = format!(
                                    "table-cell-link-{}-{}-{}",
                                    line.line_id, cell_layout.column, fragment_index
                                );
                                element
                                    .text_color(rgb(link_text_color(theme, segment.link_hover)))
                                    .debug_selector(move || selector.clone())
                            })
                            .when_some(
                                segment_text_color(
                                    &segment,
                                    ink_level_for(&segment.visual_range, &fragment_ink),
                                    display,
                                    &theme,
                                    &ink.params,
                                ),
                                |element, color| element.text_color(rgb(color)),
                            )
                            .child(line.visual_text[segment.visual_range].to_owned())
                    })
                    .collect::<Vec<_>>()
                }
            })
            .collect::<Vec<_>>();
        elements.push(
            div()
                .absolute()
                .left(px(theme.line_horizontal_padding + cell_layout.x))
                .top(px(0.0))
                .w(px(cell_layout.width))
                .h(px(row.height))
                .px(px(8.0))
                .overflow_hidden()
                .children(cell_elements),
        );
        elements.push(
            div()
                .absolute()
                .left(px(theme.line_horizontal_padding + cell_layout.x))
                .top(px(0.0))
                .w(px(1.0))
                .h(px(row.height))
                .bg(rgb(theme.table_border)),
        );
    }
    if editing && let Some(last) = row.table_cells.last() {
        elements.push(
            div()
                .absolute()
                .left(px(theme.line_horizontal_padding + last.x + last.width))
                .top(px(0.0))
                .h(px(row.height))
                .flex()
                .items_center()
                .child("|"),
        );
    }
    // The horizontal rule and the closing right border follow the same grid
    // bounds as the header tint and column borders, not the body margins: a
    // table narrower than the body must not draw rules past its last column.
    if let Some((grid_left, grid_width)) = grid_bounds {
        elements.push(
            div()
                .absolute()
                .left(px(theme.line_horizontal_padding + grid_left))
                .w(px(grid_width))
                .bottom(px(0.0))
                .h(px(1.0))
                .bg(rgb(theme.table_border))
                .debug_selector({
                    let selector = format!("table-bottom-rule-{}", line.line_id);
                    move || selector.clone()
                }),
        );
        elements.push(
            div()
                .absolute()
                .left(px(theme.line_horizontal_padding + grid_left + grid_width - 1.0))
                .top(px(0.0))
                .w(px(1.0))
                .h(px(row.height))
                .bg(rgb(theme.table_border))
                .debug_selector({
                    let selector = format!("table-right-border-{}", line.line_id);
                    move || selector.clone()
                }),
        );
    }
    if let Some((cursor_x, cursor_y, cursor_height)) = cursor_geometry {
        elements.push(
            div()
                .absolute()
                .left(px(theme.line_horizontal_padding + cursor_x))
                .top(px(cursor_y))
                .h(px(cursor_height))
                .child(cursor_overlay(theme, caret_input_mode)),
        );
    }
    styled_block_with_surface(
        div()
            .relative()
            .h(px(row.height))
            .w_full()
            .overflow_hidden()
            .children(elements),
        display,
        theme,
        zoom,
        grid_bounds.is_none(),
    )
}

#[derive(Debug, Eq, PartialEq)]
struct LineSegment {
    visual_range: Range<usize>,
    selected: bool,
    marked: bool,
    cursor_before: bool,
    /// Inside a document-find match other than the current one.
    find_match: bool,
    /// Inside the document-find bar's current match. Implies `find_match`.
    find_current_match: bool,
    /// Inline render policy for this stretch, supplied by presentation.
    display: InlineDisplay,
    /// Inside the link the pointer hovers; only the link foreground changes.
    link_hover: bool,
}

/// Foreground of link text, brightened while its link is hovered.
fn link_text_color(theme: Theme, hovered: bool) -> u32 {
    if hovered {
        theme.link_hover_foreground
    } else {
        theme.link_foreground
    }
}

/// Foreground for a plain-text syntax role. The one place a role becomes a
/// color: presentation only names the role.
pub(crate) const fn syntax_tone_color(theme: &Theme, tone: SyntaxTone) -> u32 {
    match tone {
        SyntaxTone::Heading => theme.syntax_heading,
        SyntaxTone::HeadingMinor => theme.syntax_heading_minor,
        SyntaxTone::Code => theme.syntax_code,
        SyntaxTone::Structure => theme.syntax_structure,
        SyntaxTone::Link => theme.link_foreground,
        SyntaxTone::Punctuation | SyntaxTone::Quote => theme.quote_foreground,
    }
}

/// The syntax role a segment is drawn in. A document-find background (current
/// or other match) is not readable under the syntax colors, so a stretch it
/// paints goes back to the body color, as it was before coloring existed; a
/// selected stretch keeps its color because the selection background wins there.
fn segment_syntax_tone(segment: &LineSegment) -> Option<SyntaxTone> {
    if !segment.selected && segment.find_match {
        None
    } else {
        segment.display.tone
    }
}

/// Visual ranges on `line` that belong to the hovered link, identified by the
/// link's whole source range so a same-destination neighbour is not included.
fn link_hover_visuals(line: &VisualLine, hovered: Option<SourceRange>) -> Vec<Range<usize>> {
    let Some(hovered) = hovered else {
        return Vec::new();
    };
    link_visuals(line, Some(hovered))
}

/// Visual ranges of every link on `line`, hovered or not. Their edges are
/// segment boundaries in all states so hovering never changes text splitting.
fn link_boundary_visuals(line: &VisualLine) -> Vec<Range<usize>> {
    link_visuals(line, None)
}

/// Visual ranges of the links on `line`, limited to the one whose source range
/// is `only` when given.
fn link_visuals(line: &VisualLine, only: Option<SourceRange>) -> Vec<Range<usize>> {
    line.links
        .iter()
        .filter(|link| only.is_none_or(|only| link.link_text_range == only))
        .filter_map(|link| {
            let start = line
                .source_map
                .source_to_visual(link.source_range.start, Bias::After)?
                .visual_offset
                .0;
            let end = line
                .source_map
                .source_to_visual(link.source_range.end, Bias::Before)?
                .visual_offset
                .0;
            (start < end).then_some(start..end)
        })
        .collect()
}

/// Whether a table-cell fragment has a style run whose decoration only the
/// per-segment path paints (link colour, strikethrough, code background).
fn table_fragment_needs_segments(
    style_runs: &[hane_presentation::StyleRun],
    fragment_range: &Range<usize>,
) -> bool {
    style_runs.iter().any(|run| {
        let display = run.kind.display();
        (display.link_color || display.strikethrough || display.code_background)
            && run.visual_range.start.0 < fragment_range.end
            && fragment_range.start < run.visual_range.end.0
    })
}

/// Whether a segment's div should carry the code span's `text_bg`.
///
/// GPUI paints a `TextStyleRefinement::background_color` (set by `text_bg`)
/// as part of the glyph run, above the box's own `StyleRefinement::background`
/// (set by `bg`) regardless of which method was chained first or last on the
/// element — the two live in unrelated fields painted by unrelated passes. A
/// segment inside a selected code span, or a document-find match, sets both,
/// so leaving this unguarded would hide the selection or match highlight
/// entirely underneath the code background (Issue #413 extends the Issue
/// #117 fix this guarded originally to matches).
fn segment_shows_code_background(segment: &LineSegment) -> bool {
    segment.display.code_background && !segment.selected && !segment.find_match
}

/// Combined inline policy for every style run that fully covers `range`.
pub(crate) fn inline_display_for(
    range: &Range<usize>,
    style_runs: &[hane_presentation::StyleRun],
) -> InlineDisplay {
    InlineDisplay::for_styles(style_runs.iter().filter_map(|run| {
        (range.start >= run.visual_range.start.0 && range.end <= run.visual_range.end.0)
            .then_some(run.kind)
    }))
}

/// Splits one row's stretch of visual text where the caret, the selection, the
/// IME underline or an inline style begins or ends. Everything is clamped into
/// `bounds`, so a construct that spans a soft wrap contributes to both rows.
fn clip_visual_range(source: Option<&Range<usize>>, bounds: Range<usize>) -> Option<Range<usize>> {
    let source = source?;
    let clipped = source.start.max(bounds.start)..source.end.min(bounds.end);
    (!clipped.is_empty()).then_some(clipped)
}

/// [`clip_visual_range`] applied to every one of a table cell/fragment's
/// share of the row's document-find matches.
fn clip_visual_ranges(sources: &[Range<usize>], bounds: Range<usize>) -> Vec<Range<usize>> {
    sources
        .iter()
        .filter_map(|source| clip_visual_range(Some(source), bounds.clone()))
        .collect()
}

/// A table cell/fragment's share of the row's wet ink ranges.
fn clip_ink_visuals(sources: &[(Range<usize>, u8)], bounds: Range<usize>) -> Vec<(Range<usize>, u8)> {
    sources
        .iter()
        .filter_map(|(source, level)| {
            clip_visual_range(Some(source), bounds.clone()).map(|clipped| (clipped, *level))
        })
        .collect()
}

/// A row's (or a table fragment's) share of the document-find highlight:
/// `matches` are the match visual ranges (already clipped to the row, and in
/// source order; see `BlockLayout::visual_range_on_row`), and `current` is
/// whichever one of them is the bar's current match, if any is on this row.
struct FindHighlight<'a> {
    matches: &'a [Range<usize>],
    current: Option<Range<usize>>,
}

#[cfg(test)]
fn line_segments(
    bounds: Range<usize>,
    cursor: Option<usize>,
    selected: Option<Range<usize>>,
    marked: Option<Range<usize>>,
    find: FindHighlight<'_>,
    style_runs: &[hane_presentation::StyleRun],
    body_visual_start: Option<usize>,
) -> Vec<LineSegment> {
    line_segments_with_hover(
        bounds,
        cursor,
        selected,
        marked,
        find,
        style_runs,
        body_visual_start,
        &[],
        &[],
    )
}

/// [`line_segments_with_ink`] without any wet ink.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn line_segments_with_hover(
    bounds: Range<usize>,
    cursor: Option<usize>,
    selected: Option<Range<usize>>,
    marked: Option<Range<usize>>,
    find: FindHighlight<'_>,
    style_runs: &[hane_presentation::StyleRun],
    body_visual_start: Option<usize>,
    link_ranges: &[Range<usize>],
    link_hover: &[Range<usize>],
) -> Vec<LineSegment> {
    line_segments_with_ink(
        bounds,
        cursor,
        selected,
        marked,
        find,
        style_runs,
        body_visual_start,
        link_ranges,
        link_hover,
        &[],
    )
}

/// `ink` holds the wet ink ranges (already widened to grapheme clusters) whose
/// edges split the text like any other boundary; an empty slice adds none.
#[allow(clippy::too_many_arguments)]
fn line_segments_with_ink(
    bounds: Range<usize>,
    cursor: Option<usize>,
    selected: Option<Range<usize>>,
    marked: Option<Range<usize>>,
    find: FindHighlight<'_>,
    style_runs: &[hane_presentation::StyleRun],
    body_visual_start: Option<usize>,
    link_ranges: &[Range<usize>],
    link_hover: &[Range<usize>],
    ink: &[(Range<usize>, u8)],
) -> Vec<LineSegment> {
    // Every link edge splits the text whether or not a link is hovered, so the
    // shaped runs (and therefore the geometry) do not change on hover.
    let mut boundaries = Vec::new();
    for range in link_ranges {
        boundaries.push(range.start);
        boundaries.push(range.end);
    }
    boundaries.extend(cursor);
    boundaries.extend(body_visual_start);
    for range in [selected.as_ref(), marked.as_ref()].into_iter().flatten() {
        boundaries.push(range.start);
        boundaries.push(range.end);
    }
    for range in find.matches {
        boundaries.push(range.start);
        boundaries.push(range.end);
    }
    for run in style_runs {
        boundaries.push(run.visual_range.start.0);
        boundaries.push(run.visual_range.end.0);
    }
    for (range, _) in ink {
        boundaries.push(range.start);
        boundaries.push(range.end);
    }
    partition(bounds, boundaries)
        .into_iter()
        .map(|range| LineSegment {
            selected: selected
                .as_ref()
                .is_some_and(|selected| range.start >= selected.start && range.end <= selected.end),
            marked: marked
                .as_ref()
                .is_some_and(|marked| range.start >= marked.start && range.end <= marked.end),
            cursor_before: cursor == Some(range.start),
            find_match: find
                .matches
                .iter()
                .any(|m| range.start >= m.start && range.end <= m.end),
            find_current_match: find
                .current
                .as_ref()
                .is_some_and(|m| range.start >= m.start && range.end <= m.end),
            display: inline_display_for(&range, style_runs),
            link_hover: link_hover
                .iter()
                .any(|hover| range.start >= hover.start && range.end <= hover.end),
            visual_range: range.clone(),
        })
        .collect()
}

fn body_gap_segment(row: &LayoutLine, segments: &[LineSegment]) -> Option<usize> {
    let body = row.body_visual_start?;
    (body_gap_applies(row, body))
        .then(|| {
            segments
                .iter()
                .position(|segment| segment.visual_range.start >= body)
                .or_else(|| (body == row.line_visual_range.end).then_some(segments.len()))
        })
        .flatten()
}

fn body_gap_applies(row: &LayoutLine, body: usize) -> bool {
    row.body_gap > 0.0 && body > row.line_visual_range.start && body <= row.line_visual_range.end
}

fn body_gap_element(row: &LayoutLine) -> Option<Div> {
    row.body_visual_start
        .filter(|body| body_gap_applies(row, *body))
        .map(|_| div().flex_none().w(px(row.body_gap)))
}

/// Vertical footprint of the caret's input-mode badge below the row it is
/// anchored to. `EditorView::scroll_cursor_into_view` keeps this much
/// clearance under the caret's row so the badge, which is drawn outside the
/// row's own height, is not clipped by the editor viewport's bottom edge
/// (issue #240).
pub(crate) const CARET_MODE_BADGE_HEIGHT: f32 = 11.0;

/// The caret bar itself, plus a small badge just below its active edge
/// showing the current input mode (see `caret_mode_glyph`). Both are
/// absolutely positioned inside a zero-width anchor, so neither affects the
/// row's own layout width or height.
fn cursor_overlay(theme: Theme, caret_input_mode: Option<KeyboardInputMode>) -> Div {
    let mut overlay = div().relative().flex_none().w(px(0.)).h_full().child(
        div()
            .absolute()
            .top(px(3.))
            .left(px(0.))
            .w(px(1.))
            .bottom(px(3.))
            .bg(rgb(theme.foreground)),
    );
    if let Some(glyph) = caret_mode_glyph(caret_input_mode) {
        overlay = overlay.child(
            div()
                .absolute()
                .top(relative(1.0))
                .left(px(-3.))
                .px(px(3.))
                .rounded_sm()
                .whitespace_nowrap()
                .bg(rgb(theme.code_background))
                .text_color(rgb(theme.quote_foreground))
                .text_size(px(9.))
                .line_height(px(CARET_MODE_BADGE_HEIGHT))
                .child(glyph)
                // Lets regression tests address the badge actually painted
                // for a given glyph (see `view.rs`'s
                // `caret_mode_badge_updates_through_the_real_keyboard_layout_listener`)
                // instead of calling `caret_mode_glyph` directly. A no-op
                // outside test builds.
                .debug_selector(move || format!("caret-mode-badge-{glyph}")),
        );
    }
    overlay
}

/// Maps the platform's known input mode to the small glyph shown below the
/// caret. Unknown platform state deliberately hides the badge instead of
/// claiming that direct ASCII input is active.
fn caret_mode_glyph(caret_input_mode: Option<KeyboardInputMode>) -> Option<&'static str> {
    match caret_input_mode {
        Some(KeyboardInputMode::Ascii) => Some("A"),
        Some(KeyboardInputMode::Native) => Some("あ"),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hane_editor::Selection;
    use hane_markdown::BlockIndex;
    use crate::input_mode::update_keyboard_input_mode;
    use hane_presentation::Visibility;

    fn grid_cell(column: usize, x: f32, width: f32) -> hane_presentation::TableCellLayout {
        hane_presentation::TableCellLayout {
            column,
            visual_range: 0..0,
            source_range: SourceRange::new(0, 0),
            alignment: hane_markdown::TableAlignment::Default,
            x,
            width,
            text_x: x,
            fragments: Vec::new(),
        }
    }

    #[test]
    fn table_grid_bounds_end_at_the_last_cell_not_the_body_width() {
        // Issue #513: a content-width table inside a wide body. Rules and the
        // closing border must stop at the last cell's right edge.
        let cells = [grid_cell(0, 0.0, 160.0), grid_cell(1, 160.0, 60.0)];
        assert_eq!(table_grid_bounds(&cells), Some((0.0, 220.0)));
        // Narrow, constrained table and a single column share the same rule.
        assert_eq!(table_grid_bounds(&cells[1..]), Some((160.0, 60.0)));
        assert_eq!(table_grid_bounds(&[]), None);
    }

    fn style_run(range: Range<usize>, kind: hane_presentation::StyleKind) -> hane_presentation::StyleRun {
        hane_presentation::StyleRun {
            visual_range: hane_presentation::VisualRange::new(range.start, range.end),
            kind,
        }
    }

    #[test]
    fn table_fragment_with_strikethrough_takes_the_segment_path() {
        let runs = [style_run(2..6, hane_presentation::StyleKind::Strikethrough)];
        assert!(table_fragment_needs_segments(&runs, &(0..8)));
        let segments = line_segments_with_hover(
            0..8,
            None,
            None,
            None,
            FindHighlight {
                matches: &[],
                current: None,
            },
            &runs,
            None,
            &[],
            &[],
        );
        assert!(segments
            .iter()
            .any(|segment| segment.display.strikethrough && segment.visual_range == (2..6)));
    }

    #[test]
    fn table_fragment_with_inline_code_takes_the_segment_path() {
        let runs = [style_run(2..6, hane_presentation::StyleKind::InlineCode)];
        assert!(table_fragment_needs_segments(&runs, &(0..8)));
        let segments = line_segments_with_hover(
            0..8,
            None,
            None,
            None,
            FindHighlight {
                matches: &[],
                current: None,
            },
            &runs,
            None,
            &[],
            &[],
        );
        assert!(segments
            .iter()
            .any(segment_shows_code_background));
    }

    #[test]
    fn table_fragment_without_decoration_keeps_the_fast_path() {
        let runs = [
            style_run(0..2, hane_presentation::StyleKind::Bold),
            style_run(8..10, hane_presentation::StyleKind::Strikethrough),
        ];
        assert!(!table_fragment_needs_segments(&runs, &(2..8)));
    }

    // A single-Range fixture built via `collect`, not a `Vec`-like sequence
    // literal (clippy::single_range_in_vec_init).
    fn single_find_match(range: Range<usize>) -> Vec<Range<usize>> {
        std::iter::once(range).collect()
    }

    fn code_segment(selected: bool) -> LineSegment {
        LineSegment {
            visual_range: 0..1,
            selected,
            marked: false,
            cursor_before: false,
            find_match: false,
            find_current_match: false,
            display: InlineDisplay {
                code_background: true,
                ..InlineDisplay::default()
            },
            link_hover: false,
        }
    }

    fn link_style(range: Range<usize>) -> hane_presentation::StyleRun {
        hane_presentation::StyleRun {
            visual_range: hane_presentation::VisualRange::new(range.start, range.end),
            kind: hane_presentation::StyleKind::Link,
        }
    }

    #[test]
    fn link_hover_marks_only_segments_inside_the_hovered_range() {
        let runs = [link_style(2..8), link_style(10..14)];
        let hover_ranges = std::iter::once(2..8).collect::<Vec<_>>();
        let segments = line_segments_with_hover(
            0..16,
            None,
            None,
            None,
            FindHighlight {
                matches: &[],
                current: None,
            },
            &runs,
            None,
            &[2..8, 10..14],
            &hover_ranges,
        );
        let hovered = segments
            .iter()
            .filter(|segment| segment.link_hover)
            .map(|segment| segment.visual_range.clone())
            .collect::<Vec<_>>();
        assert_eq!(hovered.len(), 1);
        assert_eq!(hovered[0], 2..8);
        assert!(
            segments
                .iter()
                .filter(|segment| segment.display.link_color)
                .any(|segment| !segment.link_hover),
            "a second link with the same style is not hovered"
        );
    }

    #[test]
    fn link_hover_keeps_selection_and_find_flags_for_the_renderer_priority() {
        let runs = [link_style(0..6)];
        let find_matches = single_find_match(0..3);
        let hover_ranges = std::iter::once(0..6).collect::<Vec<_>>();
        let segments = line_segments_with_hover(
            0..6,
            None,
            Some(0..6),
            None,
            FindHighlight {
                matches: &find_matches,
                current: Some(0..3),
            },
            &runs,
            None,
            &hover_ranges,
            &hover_ranges,
        );
        assert!(segments.iter().all(|segment| segment.link_hover));
        assert!(segments.iter().all(|segment| segment.selected));
        assert!(segments[0].find_match && segments[0].find_current_match);
    }

    #[test]
    fn link_hover_does_not_change_segment_boundaries() {
        // The link edges (2 and 8) are not style-run edges, as when a label
        // holds a nested style; they must split the text hovered or not.
        let runs = [link_style(4..6)];
        let links = single_find_match(2..8);
        let hover_ranges = single_find_match(2..8);
        let split = |hover: &[Range<usize>]| {
            line_segments_with_hover(
                0..10,
                Some(5),
                None,
                None,
                FindHighlight {
                    matches: &[],
                    current: None,
                },
                &runs,
                None,
                &links,
                hover,
            )
        };
        let idle = split(&[]);
        let hovered = split(&hover_ranges);
        let bounds = |segments: &[LineSegment]| {
            segments
                .iter()
                .map(|segment| segment.visual_range.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(bounds(&idle), bounds(&hovered));
        assert!(bounds(&idle).contains(&(2..4)));
        assert!(bounds(&idle).iter().any(|range| range.end == 8));
        assert!(idle.iter().all(|segment| !segment.link_hover));
        assert!(hovered
            .iter()
            .filter(|segment| segment.visual_range.start >= 2 && segment.visual_range.end <= 8)
            .all(|segment| segment.link_hover));
    }

    fn plain_segment() -> LineSegment {
        LineSegment {
            visual_range: 0..1,
            selected: false,
            marked: false,
            cursor_before: false,
            find_match: false,
            find_current_match: false,
            display: InlineDisplay::default(),
            link_hover: false,
        }
    }

    #[test]
    fn grapheme_expansion_never_splits_a_cluster() {
        // "e" + combining acute (bytes 0..3), then "x".
        let text = "e\u{301}x";
        assert_eq!(expand_to_grapheme_boundaries(text, 1..3), 0..3);
        assert_eq!(expand_to_grapheme_boundaries(text, 0..1), 0..3);
        assert_eq!(expand_to_grapheme_boundaries(text, 3..4), 3..4);
        // A ZWJ family emoji is one cluster.
        let family = "a\u{1F468}\u{200D}\u{1F469}b";
        let end = family.len() - 1;
        assert_eq!(expand_to_grapheme_boundaries(family, 2..end - 1), 1..end);
        assert_eq!(expand_to_grapheme_boundaries("abc", 1..2), 1..2);
    }

    #[test]
    fn ink_ranges_split_segments_and_empty_ink_changes_nothing() {
        let run = |ink: &[(Range<usize>, u8)]| {
            line_segments_with_ink(
                0..6,
                None,
                None,
                None,
                FindHighlight {
                    matches: &[],
                    current: None,
                },
                &[],
                None,
                &[],
                &[],
                ink,
            )
            .into_iter()
            .map(|segment| segment.visual_range)
            .collect::<Vec<_>>()
        };
        assert_eq!(run(&[]), vec![0..6]);
        let ink = [(2..4, 3)];
        assert_eq!(run(&ink), vec![0..2, 2..4, 4..6]);
        assert_eq!(ink_level_for(&(2..4), &ink), 3);
        assert_eq!(ink_level_for(&(0..2), &ink), 0);
        assert_eq!(ink_level_for(&(2..5), &ink), 0);
    }

    #[test]
    fn segment_text_color_recolors_plain_text_but_not_matches_or_composition() {
        use crate::theme::{DARK_THEME, DEFAULT_THEME};
        let params = crate::ink::InkParams::default();
        let display = BlockDisplay::default();
        let plain = plain_segment();
        let wet = segment_text_color(&plain, 4, display, &DEFAULT_THEME, &params)
            .expect("wet text is recolored");
        assert_ne!(wet, DEFAULT_THEME.foreground);
        assert_eq!(
            segment_text_color(&plain, 0, display, &DEFAULT_THEME, &params),
            None
        );
        let matched = LineSegment {
            find_match: true,
            ..plain_segment()
        };
        assert_eq!(
            segment_text_color(&matched, 4, display, &DEFAULT_THEME, &params),
            None
        );
        let composing = LineSegment {
            marked: true,
            ..plain_segment()
        };
        assert_eq!(
            segment_text_color(&composing, 4, display, &DEFAULT_THEME, &params),
            None
        );
        assert!(!theme_is_dark(&DEFAULT_THEME));
        assert!(theme_is_dark(&DARK_THEME));
    }

    #[test]
    fn segment_text_color_gloss_applies_to_plain_and_quote_only() {
        use crate::theme::{DARK_THEME, DEFAULT_THEME};
        let display = BlockDisplay::default();
        let quote = BlockDisplay {
            tint: BlockTint::Muted,
            ..BlockDisplay::default()
        };
        let on = crate::ink::InkParams::default();
        let off = crate::ink::InkParams {
            gloss_chroma: 0.0,
            ..on
        };
        let link = LineSegment {
            display: InlineDisplay {
                link_color: true,
                ..InlineDisplay::default()
            },
            ..plain_segment()
        };
        for theme in [DEFAULT_THEME, DARK_THEME] {
            for level in 1..=4_u8 {
                // Links keep the same color with the gloss on and off.
                assert_eq!(
                    segment_text_color(&link, level, display, &theme, &on),
                    segment_text_color(&link, level, display, &theme, &off),
                );
                for block in [display, quote] {
                    let plain = plain_segment();
                    let without = segment_text_color(&plain, level, block, &theme, &off);
                    let with = segment_text_color(&plain, level, block, &theme, &on);
                    if level >= 3 {
                        // The dark text sits near white, where the sRGB gamut
                        // can swallow a small chroma shift.
                        if !theme_is_dark(&theme) {
                            assert_ne!(with, without, "level {level}");
                        }
                    } else {
                        assert_eq!(with, without, "level {level}");
                    }
                }
            }
        }
    }

    #[test]
    fn segment_flow_colors_apply_to_dry_plain_and_quote_text_only() {
        use crate::theme::{DARK_THEME, DEFAULT_THEME};
        let display = BlockDisplay::default();
        let quote = BlockDisplay {
            tint: BlockTint::Muted,
            ..BlockDisplay::default()
        };
        let on = crate::ink::InkParams {
            flow: true,
            ..crate::ink::InkParams::default()
        };
        let off = crate::ink::InkParams {
            flow: false,
            ..on
        };
        let runs = [(0..1, 20_u8)];
        let colors = |segment: &LineSegment, level, block, theme: &Theme, params| {
            segment_flow_colors(segment, level, block, theme, params, &runs, "a")
        };
        let plain = plain_segment();
        for theme in [DEFAULT_THEME, DARK_THEME] {
            let dark = theme_is_dark(&theme);
            for (block, base) in [(display, theme.foreground), (quote, theme.quote_foreground)] {
                let result = colors(&plain, 0, block, &theme, &on);
                assert_eq!(result.len(), 1);
                assert_eq!(result[0].0, 0..1);
                assert_ne!(result[0].1, base);
                assert_eq!(result[0].1, flow_color(base, 20, dark));
                // Off, wet, and the stretches with their own meaning keep their color.
                assert!(colors(&plain, 0, block, &theme, &off).is_empty());
                for level in 1..=4_u8 {
                    assert!(colors(&plain, level, block, &theme, &on).is_empty());
                }
                for segment in [
                    LineSegment {
                        find_match: true,
                        ..plain_segment()
                    },
                    LineSegment {
                        marked: true,
                        ..plain_segment()
                    },
                    LineSegment {
                        selected: true,
                        ..plain_segment()
                    },
                    LineSegment {
                        display: InlineDisplay {
                            link_color: true,
                            ..InlineDisplay::default()
                        },
                        ..plain_segment()
                    },
                    LineSegment {
                        display: InlineDisplay {
                            monospace: true,
                            ..InlineDisplay::default()
                        },
                        ..plain_segment()
                    },
                ] {
                    assert!(colors(&segment, 0, block, &theme, &on).is_empty());
                }
            }
        }
    }

    #[test]
    fn segment_flow_colors_clip_runs_to_the_segment_and_hold_the_cap() {
        use crate::ink_flow::{FlowToken, flow_cap};
        use crate::theme::DEFAULT_THEME;
        let params = crate::ink::InkParams {
            flow: true,
            ..crate::ink::InkParams::default()
        };
        let quote = BlockDisplay {
            tint: BlockTint::Muted,
            ..BlockDisplay::default()
        };
        // A segment over visual 2..6 of a line whose runs start before and end
        // after it.
        let segment = LineSegment {
            visual_range: 2..6,
            ..plain_segment()
        };
        let runs = [(0..3, 10_u8), (3..5, 32), (5..9, 4)];
        let result = segment_flow_colors(
            &segment,
            0,
            quote,
            &DEFAULT_THEME,
            &params,
            &runs,
            "abcd",
        );
        let ranges: Vec<_> = result.iter().map(|(range, _)| range.clone()).collect();
        assert_eq!(ranges, vec![0..1, 1..3, 3..4]);
        // 32 thousandths is held to the quote's cap.
        let cap = flow_cap(FlowToken::Quote, false);
        assert_eq!(
            result[1].1,
            flow_color(DEFAULT_THEME.quote_foreground, 32.min(cap), false)
        );
    }

    #[test]
    fn band_edges_split_segments_without_recoloring() {
        let band = (2..5, 1.0_f32);
        let edges = ink_split_edges(&[(0..1, 2)], Some(&band));
        assert_eq!(edges, vec![(0..1, 2), (2..5, 0)]);
        assert_eq!(ink_split_edges(&[(0..1, 2)], None), vec![(0..1, 2)]);
        let segments = line_segments_with_ink(
            0..8,
            None,
            None,
            None,
            FindHighlight {
                matches: &[],
                current: None,
            },
            &[],
            None,
            &[],
            &[],
            &edges,
        );
        let ranges = segments
            .iter()
            .map(|segment| segment.visual_range.clone())
            .collect::<Vec<_>>();
        assert_eq!(ranges, vec![0..1, 1..2, 2..5, 5..8]);
        // The band's level-0 entry never wets the text.
        assert_eq!(ink_level_for(&(2..5), &edges), 0);
        assert_eq!(band_opacity_for(&(2..5), Some(&band)), Some(1.0));
        assert_eq!(band_opacity_for(&(3..4), Some(&band)), Some(1.0));
        assert_eq!(band_opacity_for(&(1..3), Some(&band)), None);
        assert_eq!(band_opacity_for(&(2..5), None), None);
    }

    #[test]
    fn selection_and_find_matches_keep_their_own_background_over_the_band() {
        assert!(segment_shows_band(&plain_segment()));
        let selected = LineSegment {
            selected: true,
            ..plain_segment()
        };
        assert!(!segment_shows_band(&selected));
        let matched = LineSegment {
            find_match: true,
            ..plain_segment()
        };
        assert!(!segment_shows_band(&matched));
        let current = LineSegment {
            find_match: true,
            find_current_match: true,
            ..plain_segment()
        };
        assert!(!segment_shows_band(&current));
    }

    fn soak_params(soak_enabled: bool) -> crate::ink::InkParams {
        crate::ink::InkParams {
            soak_enabled,
            ..crate::ink::InkParams::default()
        }
    }

    #[test]
    fn the_band_is_a_segment_background_only_while_the_soak_is_off() {
        let band = (0..4, 1.0_f32);
        let segment = LineSegment {
            visual_range: 1..3,
            ..plain_segment()
        };
        assert_eq!(
            segment_band_opacity(&segment, Some(&band), &soak_params(false)),
            Some(1.0)
        );
        assert_eq!(
            segment_band_opacity(&segment, Some(&band), &soak_params(true)),
            None
        );
        let selected = LineSegment {
            selected: true,
            ..segment
        };
        assert_eq!(
            segment_band_opacity(&selected, Some(&band), &soak_params(false)),
            None
        );
    }

    #[test]
    fn soak_patches_follow_the_level_and_skip_dry_stretches() {
        let params = soak_params(true);
        let ink = [(2..4, 4_u8), (4..6, 3), (6..8, 2), (8..10, 1)];
        let patches = row_soak_patches(&ink, None, &[], &params, false);
        let alphas = patches
            .iter()
            .map(|patch| (patch.visual.clone(), patch.alpha))
            .collect::<Vec<_>>();
        assert_eq!(alphas.len(), 4);
        for ((range, alpha), (expected_range, expected)) in alphas.iter().zip([
            (2..4, 0.72_f32),
            (4..6, 0.54),
            (6..8, 0.36),
            (8..10, 0.18),
        ]) {
            assert_eq!(*range, expected_range);
            assert!((alpha - expected).abs() < 1e-6, "{range:?}: {alpha}");
        }
        // Nothing wet, nothing to draw.
        assert!(row_soak_patches(&[], None, &[], &params, false).is_empty());
    }

    #[test]
    fn soak_patches_join_neighbors_with_the_same_opacity() {
        let params = soak_params(true);
        let patches = row_soak_patches(&[(0..3, 2), (3..6, 2)], None, &[], &params, true);
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].visual, 0..6);
    }

    #[test]
    fn the_band_tops_up_the_soak_and_covers_dry_stretches() {
        let params = soak_params(true);
        let band = (0..6, 1.0_f32);
        let patches = row_soak_patches(&[(2..4, 2)], Some(&band), &[], &params, false);
        let alphas = patches
            .iter()
            .map(|patch| (patch.visual.clone(), patch.alpha))
            .collect::<Vec<_>>();
        assert_eq!(alphas.len(), 3);
        // Dry parts inside the band get the band's share alone.
        assert_eq!(alphas[0].0, 0..2);
        assert!((alphas[0].1 - 0.25).abs() < 1e-6);
        assert_eq!(alphas[1].0, 2..4);
        assert!((alphas[1].1 - 0.61).abs() < 1e-6);
        assert_eq!(alphas[2].0, 4..6);
    }

    #[test]
    fn the_band_top_up_stays_off_selection_and_find_matches() {
        let params = soak_params(true);
        let band = (0..6, 1.0_f32);
        let patches = row_soak_patches(&[(2..4, 2)], Some(&band), &[2..3, 5..6], &params, false);
        let alpha_at = |at: usize| {
            patches
                .iter()
                .find(|patch| patch.visual.start <= at && at < patch.visual.end)
                .map(|patch| patch.alpha)
        };
        // The wet part itself keeps its soak; only the band's share is held back.
        assert!((alpha_at(2).unwrap() - 0.36).abs() < 1e-6);
        assert!((alpha_at(3).unwrap() - 0.61).abs() < 1e-6);
        assert_eq!(alpha_at(5), None);
        assert!((alpha_at(0).unwrap() - 0.25).abs() < 1e-6);
    }

    #[test]
    fn no_soak_patch_is_made_without_ink_or_band() {
        let params = soak_params(true);
        let range = 0..3;
        assert!(
            row_soak_patches(&[], None, std::slice::from_ref(&range), &params, false).is_empty()
        );
    }

    #[test]
    fn too_many_patches_fold_into_one_stretch_per_row() {
        let patches = vec![
            SoakPatch {
                visual: 0..2,
                alpha: 0.72,
            },
            SoakPatch {
                visual: 3..5,
                alpha: 0.36,
            },
            SoakPatch {
                visual: 6..8,
                alpha: 0.72,
            },
        ];
        let folded = coalesce_soak_patches(patches);
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].visual, 0..8);
        assert!((folded[0].alpha - 0.72).abs() < 1e-6);
        assert!(coalesce_soak_patches(Vec::new()).is_empty());
    }

    #[test]
    fn folded_patches_never_overlap_or_pass_the_alpha_cap() {
        let patches = vec![
            SoakPatch {
                visual: 0..20,
                alpha: 0.72,
            },
            SoakPatch {
                visual: 30..50,
                alpha: 0.36,
            },
            SoakPatch {
                visual: 60..80,
                alpha: 0.72,
            },
        ];
        let folded = coalesce_soak_patches(patches);
        for pair in folded.windows(2) {
            assert!(pair[0].visual.end <= pair[1].visual.start);
        }
        for strength in [
            hane_session::DryingInkStrength::Weak,
            hane_session::DryingInkStrength::Standard,
            hane_session::DryingInkStrength::Strong,
        ] {
            for dark in [false, true] {
                let cap = crate::ink::soak_alpha_cap(strength, dark);
                for at in [10, 40, 70] {
                    let transparent = folded
                        .iter()
                        .filter(|patch| patch.visual.start <= at && at < patch.visual.end)
                        .fold(1.0_f32, |rest, patch| rest * (1.0 - patch.alpha));
                    assert!(1.0 - transparent <= cap + 1e-6, "{at}");
                }
            }
        }
    }

    #[test]
    fn inline_code_background_is_held_back_inside_the_band_with_the_soak_on() {
        let band = (0..4, 1.0_f32);
        let inside = LineSegment {
            visual_range: 1..3,
            ..plain_segment()
        };
        assert!(segment_in_band(&inside, Some(&band)));
        // Soak on: the segment itself shows no band, yet the band is behind it.
        assert_eq!(
            segment_band_opacity(&inside, Some(&band), &soak_params(true)),
            None
        );
        let outside = LineSegment {
            visual_range: 3..6,
            ..plain_segment()
        };
        assert!(!segment_in_band(&outside, Some(&band)));
        let selected = LineSegment {
            selected: true,
            ..inside
        };
        assert!(!segment_in_band(&selected, Some(&band)));
        assert!(!segment_in_band(&outside, None));
    }

    #[test]
    fn the_patch_budget_counts_the_frame_ranges() {
        let range = SourceRange::new(0, 1);
        let frame = |wet: usize, band: bool| InkFrame {
            wet: vec![(range, 4); wet],
            band: band.then_some((range, 1.0)),
            params: soak_params(true),
            flow: Default::default(),
        };
        assert!(!soak_exceeds_budget(&frame(MAX_SOAK_PATCHES, false)));
        assert!(!soak_exceeds_budget(&frame(MAX_SOAK_PATCHES - 1, true)));
        assert!(soak_exceeds_budget(&frame(MAX_SOAK_PATCHES, true)));
        assert!(soak_exceeds_budget(&frame(MAX_SOAK_PATCHES + 1, false)));
    }

    #[test]
    fn the_soak_layers_add_up_to_the_patch_opacity() {
        for alpha in [0.18_f32, 0.36, 0.54, 0.72, 0.9] {
            let layers = soak_layer_alphas(alpha);
            let transparent = layers.iter().fold(1.0_f32, |rest, layer| rest * (1.0 - layer));
            assert!((1.0 - transparent - alpha).abs() < 1e-5, "{alpha}");
            // Outer layers are fainter than the opacity they build up to.
            assert!(layers.iter().all(|layer| (0.0..=1.0).contains(layer)));
            assert!(layers[0] < alpha);
        }
    }

    #[test]
    fn a_soak_patch_is_three_stacked_layers() {
        let divs = soak_patch_divs(0.54, 20.0, 80.0, 26.0, 12.0, 0xe0dfdc);
        assert_eq!(divs.len(), 3);
    }

    #[test]
    fn band_fill_uses_the_token_at_standard_strength_and_fades_by_alpha() {
        use crate::theme::{DARK_THEME, DEFAULT_THEME};
        let params = crate::ink::InkParams::default();
        assert_eq!(
            band_fill(&DEFAULT_THEME, &params, 1.0),
            rgba((DEFAULT_THEME.ink_band_background << 8) | 0xff)
        );
        assert_eq!(
            band_fill(&DARK_THEME, &params, 0.5),
            rgba((DARK_THEME.ink_band_background << 8) | 0x80)
        );
        let strong = crate::ink::InkParams {
            band_delta_l: 0.045,
            ..params
        };
        assert_ne!(
            band_fill(&DEFAULT_THEME, &strong, 1.0),
            band_fill(&DEFAULT_THEME, &params, 1.0)
        );
    }

    #[test]
    fn link_text_color_switches_only_when_hovered() {
        assert_eq!(
            link_text_color(crate::theme::DEFAULT_THEME, false),
            0x2867a9
        );
        assert_eq!(link_text_color(crate::theme::DEFAULT_THEME, true), 0x0066ff);
        assert_eq!(link_text_color(crate::theme::DARK_THEME, false), 0x79b8ff);
        assert_eq!(link_text_color(crate::theme::DARK_THEME, true), 0x40c8ff);
    }

    #[test]
    fn syntax_tone_color_maps_every_tone_in_both_themes() {
        use crate::theme::{DARK_THEME, DEFAULT_THEME};
        let light = |tone| syntax_tone_color(&DEFAULT_THEME, tone);
        let dark = |tone| syntax_tone_color(&DARK_THEME, tone);
        assert_eq!(light(SyntaxTone::Heading), 0x9a3f1c);
        assert_eq!(light(SyntaxTone::HeadingMinor), 0x7a4a2e);
        assert_eq!(light(SyntaxTone::Code), 0x2a6b57);
        assert_eq!(light(SyntaxTone::Structure), 0x9a3f1c);
        assert_eq!(light(SyntaxTone::Link), 0x2867a9);
        assert_eq!(light(SyntaxTone::Punctuation), 0x6b6259);
        assert_eq!(light(SyntaxTone::Quote), 0x6b6259);
        assert_eq!(dark(SyntaxTone::Heading), 0xf0a36b);
        assert_eq!(dark(SyntaxTone::HeadingMinor), 0xd9b08c);
        assert_eq!(dark(SyntaxTone::Code), 0x8fcbb4);
        assert_eq!(dark(SyntaxTone::Structure), 0xf0a36b);
        assert_eq!(dark(SyntaxTone::Link), 0x79b8ff);
        assert_eq!(dark(SyntaxTone::Punctuation), 0xaaa39a);
        assert_eq!(dark(SyntaxTone::Quote), 0xaaa39a);
    }

    fn toned_segment(selected: bool, find_match: bool, tone: Option<SyntaxTone>) -> LineSegment {
        LineSegment {
            visual_range: 0..1,
            selected,
            marked: false,
            cursor_before: false,
            find_match,
            find_current_match: false,
            display: InlineDisplay {
                tone,
                ..InlineDisplay::default()
            },
            link_hover: false,
        }
    }

    #[test]
    fn syntax_tone_is_suppressed_on_find_match() {
        let tone = Some(SyntaxTone::Heading);
        assert_eq!(segment_syntax_tone(&toned_segment(false, true, tone)), None);
        assert_eq!(segment_syntax_tone(&toned_segment(true, true, tone)), tone);
        assert_eq!(segment_syntax_tone(&toned_segment(false, false, tone)), tone);
        assert_eq!(segment_syntax_tone(&toned_segment(false, false, None)), None);
    }

    #[test]
    fn line_segments_split_at_syntax_run_edges() {
        // `# a`: the marker is Punctuation, the text is Heading and bold.
        let runs = [
            style_run(
                0..2,
                hane_presentation::StyleKind::Syntax(SyntaxTone::Punctuation),
            ),
            style_run(
                2..3,
                hane_presentation::StyleKind::Syntax(SyntaxTone::Heading),
            ),
            style_run(2..3, hane_presentation::StyleKind::Bold),
        ];
        let segments = line_segments(
            0..3,
            None,
            None,
            None,
            FindHighlight {
                matches: &[],
                current: None,
            },
            &runs,
            None,
        );
        let split = segments
            .iter()
            .map(|segment| {
                (
                    segment.visual_range.clone(),
                    segment.display.tone,
                    segment.display.bold,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            split,
            vec![
                (0..2, Some(SyntaxTone::Punctuation), false),
                (2..3, Some(SyntaxTone::Heading), true),
            ]
        );
    }

    #[test]
    fn plain_highlight_large_code_block_is_exact() {
        use hane_presentation::{StyleKind, StyleRun, VisualRange};
        let content = "let x = 1;";
        let mut source = String::from("```rust\n");
        for _ in 0..10_000 {
            source.push_str(content);
            source.push('\n');
        }
        source.push_str("```\n");
        let editor = Editor::new(&source);
        let index = BlockIndex::from_buffer(editor.document());
        let block = index.blocks().next().expect("code block");
        assert_eq!(block.kind, NodeKind::CodeBlock);
        let present = |visible: Range<usize>| {
            presented_block(BlockPresentationRequest {
                editor: &editor,
                block: &block,
                visible: &visible,
                joined: None,
                list_projection: None,
                fence_height_projection: None,
                table_projection: None,
                forced_disclosure: None,
                line_height: DEFAULT_LINE_HEIGHT,
                disclosure_policy: DisclosurePolicy::PlainHighlighted,
            })
            .expect("block presents")
        };
        let run = |start: usize, end: usize, tone: SyntaxTone| StyleRun {
            visual_range: VisualRange::new(start, end),
            kind: StyleKind::Syntax(tone),
        };

        // Somewhere in the middle: all content, however far from the fences.
        let middle = present(5_000..5_010);
        assert_eq!(middle.lines.len(), 10);
        for line in &middle.lines {
            assert_eq!(line.visual_text, content);
            assert_eq!(line.style_runs, vec![run(0, content.len(), SyntaxTone::Code)]);
        }
        // The opening fence: delimiter dimmed, language name a structure color.
        let top = present(0..2);
        assert_eq!(
            top.lines[0].style_runs,
            vec![
                run(0, 3, SyntaxTone::Punctuation),
                run(3, 7, SyntaxTone::Structure)
            ]
        );
        assert_eq!(
            top.lines[1].style_runs,
            vec![run(0, content.len(), SyntaxTone::Code)]
        );
        // The closing fence, found without reading the lines in between.
        let end = present(10_001..10_002);
        assert_eq!(end.lines[0].visual_text, "```");
        assert_eq!(
            end.lines[0].style_runs,
            vec![run(0, 3, SyntaxTone::Punctuation)]
        );
    }

    #[test]
    fn a_selected_code_segment_shows_the_selection_not_the_code_background() {
        // Issue #117: `text_bg` (code background) and `bg` (selection) are
        // unrelated GPUI fields painted by unrelated passes, so setting both on
        // the same div is not "last write wins" — `text_bg` always paints over
        // `bg`. Applying it here would hide the selection highlight entirely.
        assert!(!segment_shows_code_background(&code_segment(true)));
    }

    #[test]
    fn an_unselected_code_segment_keeps_its_code_background() {
        assert!(segment_shows_code_background(&code_segment(false)));
    }

    #[test]
    fn caret_mode_glyph_maps_known_modes_and_hides_unknown_state() {
        assert_eq!(caret_mode_glyph(Some(KeyboardInputMode::Ascii)), Some("A"));
        assert_eq!(
            caret_mode_glyph(Some(KeyboardInputMode::Native)),
            Some("あ")
        );
        assert_eq!(caret_mode_glyph(None), None);
    }

    #[test]
    fn caret_mode_badge_recovers_from_a_stale_unknown_reassociation_race() {
        // Issue #448: on Windows, the on_focus listener that drives
        // `caret_input_mode` can run synchronously (inside `draw_window`'s
        // `request_frame`) before the IME context is reassociated for the
        // just-refocused view, observing `None` even though the real mode
        // is known. The reassociation reload that `update_ime_enabled`
        // then triggers must correct the badge in one update, without
        // flickering through further unnecessary redraws.
        let mut caret_input_mode = Some(KeyboardInputMode::Ascii);

        // Settings page closes and returns focus to the editor while its
        // IME context is still disassociated: the stale read hides the
        // badge.
        assert!(update_keyboard_input_mode(&mut caret_input_mode, None));
        assert_eq!(caret_mode_glyph(caret_input_mode), None);

        // The post-reassociation reload observes the corrected mode and
        // the badge reappears with the right glyph.
        assert!(update_keyboard_input_mode(
            &mut caret_input_mode,
            Some(KeyboardInputMode::Native)
        ));
        assert_eq!(caret_mode_glyph(caret_input_mode), Some("あ"));

        // A duplicate reload observing the same, already-current mode
        // must not request another redraw.
        assert!(!update_keyboard_input_mode(
            &mut caret_input_mode,
            Some(KeyboardInputMode::Native)
        ));
        assert_eq!(caret_mode_glyph(caret_input_mode), Some("あ"));

        // A genuinely unknown mode (e.g. another app's window briefly
        // holds focus) still hides the badge instead of guessing ASCII.
        assert!(update_keyboard_input_mode(&mut caret_input_mode, None));
        assert_eq!(caret_mode_glyph(caret_input_mode), None);
    }

    #[test]
    fn a_selection_crossing_into_a_code_span_marks_the_overlap_as_both() {
        // Proves the precondition the fix above guards against: partitioning a
        // selection that reaches into a code run does produce a segment that is
        // simultaneously `selected` and `code_background`, not two disjoint
        // segments that would have sidestepped the conflict on their own.
        let style_runs = [hane_presentation::StyleRun {
            visual_range: hane_presentation::VisualRange::new(3, 9),
            kind: hane_presentation::StyleKind::InlineCode,
        }];
        let segments = line_segments(
            0..9,
            None,
            Some(0..6),
            None,
            FindHighlight {
                matches: &[],
                current: None,
            },
            &style_runs,
            None,
        );
        let overlap = segments
            .iter()
            .find(|segment| segment.visual_range == (3..6))
            .expect("the selected half of the code run is its own segment");
        assert!(overlap.selected);
        assert!(overlap.display.code_background);
        assert!(!segment_shows_code_background(overlap));
    }

    #[test]
    fn a_find_match_inside_a_code_span_shows_the_match_not_the_code_background() {
        // Issue #413 extends the Issue #117 guard above to document-find
        // matches: a match highlight is a `bg`, the code background is a
        // `text_bg`, and GPUI paints the latter above the former, so without
        // this guard a match inside a code span would be invisible.
        let style_runs = [hane_presentation::StyleRun {
            visual_range: hane_presentation::VisualRange::new(3, 9),
            kind: hane_presentation::StyleKind::InlineCode,
        }];
        let find_matches = single_find_match(3..6);
        let segments = line_segments(
            0..9,
            None,
            None,
            None,
            FindHighlight {
                matches: &find_matches,
                current: None,
            },
            &style_runs,
            None,
        );
        let overlap = segments
            .iter()
            .find(|segment| segment.visual_range == (3..6))
            .expect("the matched half of the code run is its own segment");
        assert!(overlap.find_match);
        assert!(overlap.display.code_background);
        assert!(!segment_shows_code_background(overlap));
    }

    /// Presents a document the way the renderer does: index first, then one
    /// `present_block` call per block.
    fn presented_lines(editor: &Editor) -> Vec<VisualLine> {
        let index = BlockIndex::from_buffer(editor.document());
        index
            .blocks()
            .flat_map(|block| {
                presented_block(BlockPresentationRequest {
                    editor,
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
                .expect("block presents")
                    .lines
            })
            .collect()
    }

    fn present_with_policy(
        editor: &Editor,
        forced_disclosure: Option<SourceRange>,
        disclosure_policy: DisclosurePolicy,
    ) -> Vec<VisualLine> {
        let index = BlockIndex::from_buffer(editor.document());
        index
            .blocks()
            .flat_map(|block| {
                presented_block(BlockPresentationRequest {
                    editor,
                    block: &block,
                    visible: &(0..usize::MAX),
                    joined: None,
                    list_projection: None,
                    fence_height_projection: None,
                    table_projection: None,
                    forced_disclosure,
                    line_height: DEFAULT_LINE_HEIGHT,
                    disclosure_policy,
                })
                .expect("block presents")
                .lines
            })
            .collect()
    }

    #[test]
    fn reading_policy_keeps_markers_closed_under_caret_selection_and_find() {
        // `Editor::new` puts the caret at offset 0, which opens the line's
        // markers while editing.
        let editor = Editor::new("**bold** text");
        let editing = present_with_policy(&editor, None, DisclosurePolicy::Editing);
        assert_eq!(editing[0].visual_text, "**bold** text");
        let reading = present_with_policy(&editor, None, DisclosurePolicy::Reading);
        assert_eq!(reading[0].visual_text, "bold text");
        assert_eq!(reading[0].disclosure, None);

        // A find match that lands on hidden markers must not open them either.
        let forced = Some(SourceRange::new(0, 2));
        let reading = present_with_policy(&editor, forced, DisclosurePolicy::Reading);
        assert_eq!(reading[0].visual_text, "bold text");
        assert_eq!(reading[0].disclosure, None);
    }

    #[test]
    fn reading_policy_expected_disclosures_are_all_closed() {
        let editor = Editor::new("**bold** text\n\n> quote\n");
        let index = BlockIndex::from_buffer(editor.document());
        for block in index.blocks() {
            let span = block_line_span(editor.document(), &block).expect("block span");
            let editing = expected_block_disclosures(
                &editor,
                &block,
                &span,
                None,
                None,
                DisclosurePolicy::Editing,
            )
            .expect("editing disclosures");
            let reading = expected_block_disclosures(
                &editor,
                &block,
                &span,
                None,
                Some(SourceRange::new(0, 2)),
                DisclosurePolicy::Reading,
            )
            .expect("reading disclosures");
            assert!(reading.iter().all(|(_, disclosure)| disclosure.is_none()));
            assert_eq!(reading.len(), editing.len());
        }
    }

    #[test]
    fn a_bare_cr_paragraph_boundary_renders_its_own_blank_line_like_lf() {
        // `RopeBuffer` and `BlockIndex` split physical lines on a bare CR the
        // same way they do on `\n`: "a\r\rb" is three physical lines ("a\r",
        // the blank "\r", and "b"), the first two tiling into the paragraph
        // "a" and the third into the paragraph "b" — the same shape
        // "a\n\nb" already has. Neither block ever presents the sibling
        // block's bytes.
        let editor = Editor::new("a\r\rb");
        let index = BlockIndex::from_buffer(editor.document());
        assert_eq!(index.len(), 2, "a bare-CR blank line splits the paragraph");
        let texts = presented_lines(&editor)
            .iter()
            .map(|line| line.visual_text.clone())
            .collect::<Vec<_>>();
        assert_eq!(texts, vec!["a".to_string(), String::new(), "b".to_string()]);
    }

    #[test]
    fn shared_line_boundary_belongs_only_to_the_following_line() {
        let first = SourceRange::new(0, 4);
        let second = SourceRange::new(4, 8);
        let cursor = SourceOffset(4);
        assert!(!line_owns_cursor(first, cursor, false));
        assert!(line_owns_cursor(second, cursor, true));
    }

    #[test]
    fn document_end_belongs_to_the_final_line() {
        assert!(line_owns_cursor(
            SourceRange::new(4, 8),
            SourceOffset(8),
            true
        ));
    }

    #[test]
    fn trailing_empty_line_exclusively_owns_document_end() {
        let content_line = SourceRange::new(0, 4);
        let trailing_empty_line = SourceRange::new(4, 4);
        let cursor = SourceOffset(4);
        assert!(!line_owns_cursor(content_line, cursor, false));
        assert!(line_owns_cursor(trailing_empty_line, cursor, true));
    }

    fn row(range: Range<usize>, wrap: LineWrap) -> LayoutLine {
        LayoutLine {
            line: 0,
            line_id: 0,
            fragment: 0,
            wrap,
            visual_range: hane_presentation::VisualRange::new(range.start, range.end),
            line_visual_range: range,
            source_range: SourceRange::new(0, 0),
            y: 0.0,
            height: 26.0,
            text_x_origin: 0.0,
            body_x_origin: 0.0,
            effective_width: 80.0,
            marker_x_origin: None,
            body_visual_start: None,
            marker_visual_range: None,
            marker_body_gap: 0.0,
            body_gap: 0.0,
            quote_bar_x_origin: None,
            table_cells: Vec::new(),
        }
    }

    #[test]
    fn quote_bar_insets_join_matching_visual_rows_only() {
        let first_depth = QuoteBarIdentity {
            x_origin: 14.0,
            depth: 1,
            owner: SourceRange::new(0, 10),
        };
        let nested_depth = QuoteBarIdentity {
            x_origin: 30.0,
            depth: 2,
            owner: SourceRange::new(10, 20),
        };

        assert_eq!(
            quote_bar_insets(Some(first_depth), None, Some(first_depth)),
            (QUOTE_BAR_EDGE_INSET, 0.0),
            "the first soft-wrapped row keeps only the block's top inset"
        );
        assert_eq!(
            quote_bar_insets(Some(first_depth), Some(first_depth), Some(first_depth)),
            (0.0, 0.0),
            "a middle visual row joins the bars above and below it"
        );
        assert_eq!(
            quote_bar_insets(Some(first_depth), Some(first_depth), None),
            (0.0, QUOTE_BAR_EDGE_INSET),
            "the final row keeps only the block's bottom inset"
        );
        assert_eq!(
            quote_bar_insets(Some(first_depth), Some(first_depth), Some(nested_depth)),
            (0.0, QUOTE_BAR_EDGE_INSET),
            "a quote-depth boundary must not join unlike bars"
        );
        assert_eq!(
            quote_bar_insets(Some(nested_depth), Some(first_depth), None),
            (QUOTE_BAR_EDGE_INSET, QUOTE_BAR_EDGE_INSET),
            "a changed quote depth starts a new bar"
        );
    }

    #[test]
    fn quote_bar_layout_joins_soft_wraps_but_not_a_quote_depth_change() {
        let source = "outside\n\n> one two three four five six seven eight nine\n> > nested\n";
        // Keep the quote inactive: a caret in the first quote discloses its
        // prefix, intentionally changing that row's bar geometry.
        let editor = Editor::new(source);
        let index = BlockIndex::from_buffer(editor.document());
        let block = index
            .blocks()
            .find(|block| block.kind == hane_markdown::NodeKind::Quote)
            .expect("quote block");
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
        .expect("quote block presents");
        let layout = hane_presentation::layout_block(
            &visual,
            80.0,
            &hane_presentation::testing::FixedAdvanceShaper::default(),
        );

        let soft_wrap_index = layout
            .lines
            .windows(2)
            .position(|rows| rows[0].line == rows[1].line && rows[0].wrap == LineWrap::Soft)
            .expect("quoted text wraps into adjacent visual rows");
        let soft_wrap = &layout.lines[soft_wrap_index..soft_wrap_index + 2];
        let first = quote_bar_identity(&soft_wrap[0], &visual.lines[soft_wrap[0].line]);
        let second = quote_bar_identity(&soft_wrap[1], &visual.lines[soft_wrap[1].line]);
        assert!(first.is_some() && second.is_some());
        assert_eq!(
            first.map(|identity| identity.owner),
            second.map(|identity| identity.owner)
        );
        assert_eq!(
            quote_bar_insets(first, None, second),
            (QUOTE_BAR_EDGE_INSET, 0.0),
            "the bar remains continuous across a soft-wrap boundary"
        );

        let depth_boundary_index = layout
            .lines
            .windows(2)
            .position(|rows| {
                let first_depth = visual.lines[rows[0].line].quote.map(|quote| quote.depth);
                let second_depth = visual.lines[rows[1].line].quote.map(|quote| quote.depth);
                first_depth.is_some() && first_depth != second_depth
            })
            .expect("quote depth changes between adjacent rows");
        let previous = &layout.lines[depth_boundary_index];
        let current = &layout.lines[depth_boundary_index + 1];
        let previous = quote_bar_identity(previous, &visual.lines[previous.line]);
        let current = quote_bar_identity(current, &visual.lines[current.line]);
        assert!(previous.is_some() && current.is_some());
        assert_eq!(
            quote_bar_insets(current, previous, None).0,
            QUOTE_BAR_EDGE_INSET,
            "a changed quote depth starts a new bar"
        );
    }

    #[test]
    fn quote_bar_layout_keeps_separate_list_item_quotes_separate() {
        let source = "- > first\n- > second\n";
        let editor = Editor::new(source);
        let index = BlockIndex::from_buffer(editor.document());
        let block = index
            .blocks()
            .find(|block| matches!(block.kind, hane_markdown::NodeKind::List { .. }))
            .expect("list block");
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
        .expect("list block presents");
        let layout = hane_presentation::layout_block(
            &visual,
            160.0,
            &hane_presentation::testing::FixedAdvanceShaper::default(),
        );
        let quoted_rows = layout
            .lines
            .iter()
            .filter_map(|row| {
                visual
                    .lines
                    .get(row.line)
                    .and_then(|line| quote_bar_identity(row, line))
            })
            .collect::<Vec<_>>();

        assert_eq!(
            quoted_rows.len(),
            2,
            "each list item contributes one quote row"
        );
        assert_eq!(quoted_rows[0].depth, quoted_rows[1].depth);
        assert_eq!(quoted_rows[0].x_origin, quoted_rows[1].x_origin);
        assert_ne!(quoted_rows[0].owner, quoted_rows[1].owner);
        assert_eq!(
            quote_bar_insets(Some(quoted_rows[0]), None, Some(quoted_rows[1])),
            (QUOTE_BAR_EDGE_INSET, QUOTE_BAR_EDGE_INSET),
            "separate quote owners must keep both bar edges"
        );
    }

    #[test]
    fn only_a_break_the_source_makes_owns_the_caret_past_the_last_character() {
        let soft = row(0..6, LineWrap::Soft);
        let hard = row(6..12, LineWrap::Hard);
        assert!(row_owns_visual(&soft, 0));
        assert!(row_owns_visual(&soft, 5));
        assert!(
            !row_owns_visual(&soft, 6),
            "a wrap point belongs to the row that starts there, not to the one it ends"
        );
        assert!(row_owns_visual(&hard, 6));
        assert!(
            row_owns_visual(&hard, 12),
            "the position after the last character of a source line is on that line"
        );
    }

    #[test]
    fn a_row_paints_only_its_own_stretch_of_the_line() {
        // Selection and IME ranges that reach past the row are clipped to it, so
        // a construct spanning a soft wrap is painted on both rows and neither
        // row draws outside its own text.
        let segments = line_segments(
            6..12,
            Some(3),
            Some(0..9),
            None,
            FindHighlight {
                matches: &[],
                current: None,
            },
            &[],
            None,
        );
        assert_eq!(
            segments.first().map(|segment| segment.visual_range.start),
            Some(6)
        );
        assert_eq!(
            segments.last().map(|segment| segment.visual_range.end),
            Some(12)
        );
        assert!(
            segments.iter().all(|segment| !segment.cursor_before),
            "a caret before the row is not drawn on it"
        );
        assert!(segments.iter().any(|segment| segment.selected));
    }

    #[test]
    fn selection_and_ime_boundaries_split_only_the_affected_text() {
        assert_eq!(
            line_segments(
                0..12,
                Some(3),
                Some(3..9),
                Some(6..12),
                FindHighlight {
                    matches: &[],
                    current: None,
                },
                &[],
                None,
            ),
            vec![
                LineSegment {
                    visual_range: 0..3,
                    selected: false,
                    marked: false,
                    cursor_before: false,
                    find_match: false,
                    find_current_match: false,
                    display: InlineDisplay::default(),
                    link_hover: false,
                },
                LineSegment {
                    visual_range: 3..6,
                    selected: true,
                    marked: false,
                    cursor_before: true,
                    find_match: false,
                    find_current_match: false,
                    display: InlineDisplay::default(),
                    link_hover: false,
                },
                LineSegment {
                    visual_range: 6..9,
                    selected: true,
                    marked: true,
                    cursor_before: false,
                    find_match: false,
                    find_current_match: false,
                    display: InlineDisplay::default(),
                    link_hover: false,
                },
                LineSegment {
                    visual_range: 9..12,
                    selected: false,
                    marked: true,
                    cursor_before: false,
                    find_match: false,
                    find_current_match: false,
                    display: InlineDisplay::default(),
                    link_hover: false,
                },
            ]
        );
    }

    #[test]
    fn find_match_boundaries_split_the_affected_text_and_mark_the_current_one() {
        let find_matches = vec![3..6, 6..9];
        let segments = line_segments(
            0..12,
            None,
            None,
            None,
            FindHighlight {
                matches: &find_matches,
                current: Some(6..9),
            },
            &[],
            None,
        );
        assert_eq!(
            segments,
            vec![
                LineSegment {
                    visual_range: 0..3,
                    selected: false,
                    marked: false,
                    cursor_before: false,
                    find_match: false,
                    find_current_match: false,
                    display: InlineDisplay::default(),
                    link_hover: false,
                },
                LineSegment {
                    visual_range: 3..6,
                    selected: false,
                    marked: false,
                    cursor_before: false,
                    find_match: true,
                    find_current_match: false,
                    display: InlineDisplay::default(),
                    link_hover: false,
                },
                LineSegment {
                    visual_range: 6..9,
                    selected: false,
                    marked: false,
                    cursor_before: false,
                    find_match: true,
                    find_current_match: true,
                    display: InlineDisplay::default(),
                    link_hover: false,
                },
                LineSegment {
                    visual_range: 9..12,
                    selected: false,
                    marked: false,
                    cursor_before: false,
                    find_match: false,
                    find_current_match: false,
                    display: InlineDisplay::default(),
                    link_hover: false,
                },
            ]
        );
    }

    #[test]
    fn a_selected_find_match_still_shows_selected_rather_than_only_the_match_flag() {
        // Both flags are set on the overlap; the renderer (not this function)
        // decides selection wins the paint so the body's own selection state
        // is never hidden underneath a match highlight (Issue #413).
        let find_matches = single_find_match(0..6);
        let segments = line_segments(
            0..6,
            None,
            Some(0..6),
            None,
            FindHighlight {
                matches: &find_matches,
                current: Some(0..6),
            },
            &[],
            None,
        );
        assert_eq!(segments.len(), 1);
        assert!(segments[0].selected);
        assert!(segments[0].find_match);
        assert!(segments[0].find_current_match);
    }

    #[test]
    fn body_gap_is_inserted_once_when_body_has_multiple_paint_segments() {
        let mut row = row(0..12, LineWrap::Hard);
        row.body_visual_start = Some(3);
        row.marker_body_gap = 8.0;
        row.body_gap = 8.0;
        let segments = line_segments(
            0..12,
            None,
            Some(5..9),
            Some(7..11),
            FindHighlight {
                matches: &[],
                current: None,
            },
            &[],
            row.body_visual_start,
        );
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.visual_range.clone())
                .collect::<Vec<_>>(),
            vec![0..3, 3..5, 5..7, 7..9, 9..11, 11..12]
        );
        assert_eq!(body_gap_segment(&row, &segments), Some(1));
    }

    #[test]
    fn body_gap_is_inserted_before_terminal_caret_when_body_is_empty() {
        let mut row = row(0..4, LineWrap::Hard);
        row.body_visual_start = Some(4);
        row.marker_body_gap = 8.0;
        row.body_gap = 8.0;
        let segments = line_segments(
            0..4,
            None,
            None,
            None,
            FindHighlight {
                matches: &[],
                current: None,
            },
            &[],
            row.body_visual_start,
        );

        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.visual_range.clone())
                .collect::<Vec<_>>(),
            vec![0..4]
        );
        assert_eq!(body_gap_segment(&row, &segments), Some(segments.len()));
    }

    #[test]
    fn list_body_boundary_splits_paint_segments_without_adding_text() {
        let segments = line_segments(
            0..8,
            None,
            None,
            None,
            FindHighlight {
                matches: &[],
                current: None,
            },
            &[],
            Some(3),
        );
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.visual_range.clone())
                .collect::<Vec<_>>(),
            vec![0..3, 3..8]
        );
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.visual_range.len())
                .sum::<usize>(),
            8
        );
    }

    #[test]
    fn a_fenced_block_presents_every_line_as_literal_code() {
        let editor = Editor::new("```rust\nlet x = **1**;\n```\n\nafter\n");
        let lines = presented_lines(&editor);
        for (line, visual) in lines.iter().enumerate().take(3) {
            assert_eq!(
                visual.display().surface,
                BlockSurface::Code,
                "line {line} is inside the fence"
            );
        }
        // The literal `**1**` keeps its asterisks: nothing inside a fence is
        // read as inline markup.
        assert_eq!(lines[1].visual_text, "let x = **1**;");
        // The blank line tiling folded into the code block is not code.
        assert_eq!(lines[3].display().surface, BlockSurface::Default);
        assert_eq!(lines[4].visual_text, "after");
    }

    #[test]
    fn a_fenced_block_hides_its_delimiters_and_info_string() {
        let mut editor = Editor::new("```rust\nlet answer = 42;\n```\n");
        // `Editor::new` always places the caret at offset 0, and the disclosure
        // policy keeps a marker visible when the caret touches it (see
        // `cjk_emphasis_is_italic_through_the_same_render_policy_as_ascii`); the
        // opening fence starts at offset 0 here, so the caret must move off it to
        // exercise the construct's inactive (hidden-delimiter) presentation.
        editor
            .set_selection(Selection::caret(SourceOffset(12)))
            .unwrap();
        let lines = presented_lines(&editor);
        assert_eq!(lines[0].visual_text, "");
        assert_eq!(lines[1].visual_text, "let answer = 42;");
        assert_eq!(lines[2].visual_text, "", "the closing fence collapses");
        assert_eq!(
            lines[2].height(),
            0.0,
            "a fully hidden closing fence must not reserve an empty row"
        );
        assert!(
            lines[0]
                .source_map
                .segments
                .iter()
                .any(|segment| segment.visibility == Visibility::HiddenMarkup)
        );
    }

    #[test]
    fn inactive_bare_fence_rows_have_zero_height_and_editing_restores_it() {
        let source = "```\ncode\n```\n";
        let code_offset = source.find("code").unwrap() + 1;
        let closing_offset = source.rfind("```").unwrap() + 1;
        let mut editor = Editor::new(source);

        editor
            .set_selection(Selection::caret(SourceOffset(code_offset)))
            .unwrap();
        let inactive = presented_lines(&editor);
        assert_eq!(inactive[0].visual_text, "");
        assert_eq!(inactive[0].height(), 0.0);
        assert_eq!(inactive[2].visual_text, "");
        assert_eq!(inactive[2].height(), 0.0);
        assert!(
            inactive[1].height() > 0.0,
            "an empty structural fence row must not collapse code content"
        );

        editor
            .set_selection(Selection::caret(SourceOffset(1)))
            .unwrap();
        let editing_opening = presented_lines(&editor);
        assert!(
            editing_opening[0].height() > 0.0,
            "editing the opening fence restores its row height"
        );

        editor
            .set_selection(Selection::caret(SourceOffset(closing_offset)))
            .unwrap();
        let editing_closing = presented_lines(&editor);
        assert!(
            editing_closing[2].height() > 0.0,
            "editing the closing fence restores its row height"
        );

        let mut whitespace_only = Editor::new("~~~   \ncode\n~~~\n");
        whitespace_only
            .set_selection(Selection::caret(SourceOffset(7)))
            .unwrap();
        let inactive_whitespace = presented_lines(&whitespace_only);
        assert_eq!(
            inactive_whitespace[0].height(),
            0.0,
            "whitespace after an inactive opening fence is not a visible label"
        );

        whitespace_only
            .set_selection(Selection::caret(SourceOffset(4)))
            .unwrap();
        let editing_whitespace = presented_lines(&whitespace_only);
        assert!(
            editing_whitespace[0].height() > 0.0,
            "editing whitespace after the opening delimiter restores the row height"
        );
    }

    #[test]
    fn clipped_inactive_fences_do_not_reserve_virtual_space() {
        let source = "```\nfirst\nsecond\n```";
        let mut editor = Editor::new(source);
        editor
            .set_selection(Selection::caret(SourceOffset(
                source.find("first").unwrap() + 1,
            )))
            .unwrap();
        let index = BlockIndex::from_buffer(editor.document());
        let block = index.blocks().next().expect("one fenced block");

        let full = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &(0..4),
            joined: None,
            list_projection: None,
            fence_height_projection: None,
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: DisclosurePolicy::Editing,
        })
        .expect("full block presents");
        let clipped = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &(1..3),
            joined: None,
            list_projection: None,
            fence_height_projection: None,
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: DisclosurePolicy::Editing,
        })
        .expect("middle code rows present");

        assert_eq!(clipped.lines_before, 1);
        assert_eq!(clipped.lines_after, 1);
        assert_eq!(clipped.leading_space(), 0.0);
        assert_eq!(clipped.trailing_space(), 0.0);
        assert_eq!(
            clipped.height(),
            full.height(),
            "clipping the hidden fence rows must not change the block's visual height"
        );
    }

    #[test]
    fn next_line_start_does_not_restore_the_previous_nested_fence_height() {
        let source = "- item\n  ```\n  code\n  ```";
        let mut editor = Editor::new(source);
        let code_start = source.find("code").expect("code row");
        editor
            .set_selection(Selection::caret(SourceOffset(code_start)))
            .unwrap();
        let index = BlockIndex::from_buffer(editor.document());
        let block = index.blocks().next().expect("one list block");
        let projection = index.list_projection(&block).expect("formal projection");
        let visual = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &(0..4),
            joined: None,
            list_projection: Some(projection),
            fence_height_projection: None,
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: DisclosurePolicy::Editing,
        })
        .expect("nested fenced code presents");

        let opening = visual
            .lines
            .iter()
            .find(|line| line.line_id == 1)
            .expect("opening fence line");
        assert_eq!(
            opening.height(),
            0.0,
            "a caret at the following code-row start does not own the opening fence row"
        );
    }
    #[test]
    fn clipped_nested_fences_do_not_reserve_virtual_space() {
        let source = "- item\n  ```\n  code\n  ```";
        let mut editor = Editor::new(source);
        editor
            .set_selection(Selection::caret(SourceOffset(
                source.find("code").unwrap() + 1,
            )))
            .unwrap();
        let index = BlockIndex::from_buffer(editor.document());
        let block = index.blocks().next().expect("one list block");
        let projection = index
            .list_projection(&block)
            .expect("nested code projection");
        let fence_heights = index
            .fence_height_projection(&block)
            .expect("nested fence height projection");

        let full = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &(0..4),
            joined: None,
            list_projection: Some(projection),
            fence_height_projection: Some(fence_heights),
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: DisclosurePolicy::Editing,
        })
        .expect("full nested block presents");
        let clipped = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &(2..3),
            joined: None,
            list_projection: Some(projection),
            fence_height_projection: Some(fence_heights),
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: DisclosurePolicy::Editing,
        })
        .expect("nested code content presents");

        assert_eq!(clipped.lines_before, 2);
        assert_eq!(clipped.lines_after, 1);
        assert_eq!(clipped.leading_space(), DEFAULT_LINE_HEIGHT);
        assert_eq!(clipped.trailing_space(), 0.0);
        assert_eq!(
            clipped.height(),
            full.height(),
            "nested hidden fence rows must not reappear as virtual space"
        );
    }
    #[test]
    fn a_leading_blank_line_before_the_first_block_does_not_misidentify_the_opening_fence() {
        // Block ordinal 0's tiled span absorbs a leading blank line (tiling
        // rule: leading bytes before the first block belong to block 0), so
        // its own `span.start` is the blank line, not the fence. Fence
        // detection must still find the block's real first content line.
        let editor = Editor::new("\n```rust\nlet answer = 42;\n```");
        let lines = presented_lines(&editor);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].visual_text, "");
        assert_eq!(
            lines[1].visual_text, "",
            "the real opening fence collapses, not the leading blank line"
        );
        assert_eq!(lines[2].visual_text, "let answer = 42;");
        assert_eq!(lines[3].visual_text, "", "the closing fence collapses");
    }

    #[test]
    fn a_deeply_scrolled_huge_fenced_block_still_validates_its_closing_fence() {
        // The opening fence sits thousands of lines above the render window.
        // Presenting only a window near the end must still resolve the
        // closing fence correctly without reading the lines in between.
        let mut source = String::from("```rust\n");
        for i in 0..5_000 {
            source.push_str(&format!("let x{i} = {i};\n"));
        }
        source.push_str("```\n");
        let closing_line = source[..source.rfind("```\n").unwrap()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        let editor = Editor::new(&source);
        let index = BlockIndex::from_buffer(editor.document());
        assert_eq!(index.len(), 1, "one fenced code block");
        let block = index.block(0).unwrap();
        let visual = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &(closing_line..closing_line + 1),
            joined: None,
            list_projection: None,
            fence_height_projection: None,
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: DisclosurePolicy::Editing,
        })
        .expect("closing fence line presents");
        assert_eq!(visual.lines.len(), 1);
        assert_eq!(
            visual.lines[0].visual_text, "",
            "the closing fence still collapses without reading the opening"
        );
    }

    #[test]
    fn phase3_line_discloses_only_the_active_construct() {
        let editor = Editor::new("# **bold** and _italic_");
        let block = &presented_lines(&editor)[0];
        assert_eq!(block.visual_text, "# bold and italic");
        assert_eq!(block.disclosure, Some(SourceRange::empty(0)));
        assert_eq!(block.display().weight, BlockWeight::Semibold);
        assert_eq!(block_font_size(block, 1.0), 24.0);
        // Asserted through the render policy, not the Markdown style kind: the UI
        // only ever sees `InlineDisplay`.
        let bold = block.visual_text.find("bold").unwrap();
        assert!(inline_display_for(&(bold..bold + "bold".len()), &block.style_runs).bold);
        let italic = block.visual_text.find("italic").unwrap();
        assert!(inline_display_for(&(italic..italic + "italic".len()), &block.style_runs).italic);
    }

    #[test]
    fn cjk_emphasis_is_italic_through_the_same_render_policy_as_ascii() {
        // The render policy the paint layer reads (`InlineDisplay`) must not
        // depend on the emphasized text being ASCII: `*漢字*` marks the same
        // bytes italic as `*bold*` marks bold, through the identical
        // `StyleKind::Italic` -> `InlineDisplay` path.
        //
        // The source deliberately does not start with a marker byte: `Editor::new`
        // always places the caret at offset 0, and the disclosure policy keeps a
        // marker visible when the caret touches it, so a paragraph that opened with
        // `*` would leave that one marker undisclosed regardless of script.
        let editor = Editor::new("emphasis: *漢字ひらがな* and **太字**");
        let block = &presented_lines(&editor)[0];
        assert_eq!(block.visual_text, "emphasis: 漢字ひらがな and 太字");

        let italic = block.visual_text.find("漢字ひらがな").unwrap();
        let italic_range = italic..italic + "漢字ひらがな".len();
        assert!(inline_display_for(&italic_range, &block.style_runs).italic);

        let bold = block.visual_text.find("太字").unwrap();
        let bold_range = bold..bold + "太字".len();
        assert!(inline_display_for(&bold_range, &block.style_runs).bold);
    }

    #[test]
    fn a_marker_pair_far_apart_resolves_regardless_of_the_visible_window() {
        // A blank-line-free paragraph long enough that a fixed-radius join
        // window around the scrolled viewport would miss one side of this
        // Strong construct entirely: the closing marker is written more than
        // 200 lines below the opening one, and neither is inside `visible`.
        let mut source = String::from("**bold\n");
        for line in 0..300 {
            source.push_str(&format!("filler line {line}\n"));
        }
        source.push_str("end**\n");
        let editor = Editor::new(&source);
        let index = BlockIndex::from_buffer(editor.document());
        let block = index.blocks().next().expect("one paragraph block");
        let visible = 150..155;
        let visual = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &visible,
            joined: None,
            list_projection: None,
            fence_height_projection: None,
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: DisclosurePolicy::Editing,
        })
        .expect("block presents");
        let rendered = visual
            .lines
            .iter()
            .find(|line| line.line_id as usize == 152)
            .expect("line inside the visible window is presented");
        assert!(
            rendered
                .style_runs
                .iter()
                .any(|run| run.kind == hane_presentation::StyleKind::Bold),
            "the Strong construct must resolve even though both its markers sit \
             outside a fixed-radius window around the scrolled viewport"
        );
    }

    #[test]
    fn a_byte_large_low_line_count_paragraph_does_not_sync_parse_the_whole_block() {
        // The line-count budget alone would classify this three-line paragraph
        // as small, but its source exceeds the byte budget. With no cached
        // JoinedParse, presenting only the middle line must therefore stay on
        // the bounded render-window path instead of copying and parsing the
        // complete block synchronously. The opening/closing Strong markers are
        // deliberately outside the visible line, so resolving Bold here would
        // prove that the whole block was still read.
        let half = "x".repeat(JOIN_SYNC_BYTE_BUDGET / 2 + 32);
        let source = format!("**{half}\n{half}\nend**\n");
        let editor = Editor::new(&source);
        let index = BlockIndex::from_buffer(editor.document());
        let block = index.blocks().next().expect("one paragraph block");
        let span = block_line_span(editor.document(), &block).expect("block spans lines");
        assert!(span.len() <= JOIN_SYNC_LINE_BUDGET);
        assert!(!block_fits_sync_join_budget(&block, &span));

        let visible = 1..2;
        let visual = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &visible,
            joined: None,
            list_projection: None,
            fence_height_projection: None,
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: DisclosurePolicy::Editing,
        })
        .expect("block presents");
        assert_eq!(visual.lines.len(), 1);
        assert_eq!(visual.lines[0].line_id, 1);
        assert!(
            visual.lines[0]
                .style_runs
                .iter()
                .all(|run| run.kind != hane_presentation::StyleKind::Bold),
            "a byte-large block must not be whole-span parsed synchronously just because it has few lines"
        );
    }

    /// A paragraph of 100,000 lines with no blank line in it, so the whole
    /// document is one block (see `VisualBlock`'s doc in `hane_presentation`).
    fn huge_paragraph() -> String {
        let mut source = String::from("**bold\n");
        for line in 0..100_000 {
            source.push_str(&format!("filler line {line}\n"));
        }
        source.push_str("end**\n");
        source
    }

    #[test]
    fn a_huge_joinable_paragraph_presents_only_its_visible_window_without_a_cached_parse() {
        // Without a cached whole-span `JoinedParse`, `presented_block` must not
        // read, join and reparse this whole 100,000-line paragraph on this
        // call: the sync budgets bound it to `visible`'s own lines instead.
        // The Strong construct's markers sit at the very start and very end of
        // the block, nowhere near `visible`, so this also proves the bound is
        // actually in effect: were the whole span still read and parsed here,
        // the construct would resolve regardless of the window, exactly as it
        // does in the smaller `a_marker_pair_far_apart_resolves_...` case above.
        let source = huge_paragraph();
        let editor = Editor::new(&source);
        let index = BlockIndex::from_buffer(editor.document());
        let block = index.blocks().next().expect("one paragraph block");
        let visible = 50_000..50_005;
        let visual = presented_block(BlockPresentationRequest {
            editor: &editor,
            block: &block,
            visible: &visible,
            joined: None,
            list_projection: None,
            fence_height_projection: None,
            table_projection: None,
            forced_disclosure: None,
            line_height: DEFAULT_LINE_HEIGHT,
            disclosure_policy: DisclosurePolicy::Editing,
        })
        .expect("block presents");
        assert!(
            visual
                .lines
                .iter()
                .all(|line| visible.contains(&(line.line_id as usize))),
            "only the visible window's lines are presented, not the whole block"
        );
        assert!(
            visual
                .lines
                .iter()
                .flat_map(|line| &line.style_runs)
                .all(|run| run.kind != hane_presentation::StyleKind::Bold),
            "a marker pair far outside the visible window does not resolve when \
             the block is too large to read and reparse synchronously and no \
             cached whole-span parse was supplied"
        );
    }

    #[test]
    fn a_cached_whole_span_parse_resolves_a_huge_paragraphs_markers_regardless_of_scroll_position()
    {
        // The counterpart to the test above: once a `JoinedParse` covering the
        // whole block is available (as `EditorView::schedule_joined_parse`
        // computes off the render path), the same far-apart Strong construct
        // resolves correctly for a window deep inside the paragraph, with no
        // dependency on where that window happens to sit — resolving the
        // review concern that a fixed context window's result would change
        // with scroll position.
        let source = huge_paragraph();
        let editor = Editor::new(&source);
        let index = BlockIndex::from_buffer(editor.document());
        let block = index.blocks().next().expect("one paragraph block");
        let document = editor.document();
        let span = block_line_span(document, &block).expect("block spans lines");
        let content_end = span.end - hane_presentation::trailing_blank_lines(document, &span);
        let joined = hane_presentation::parse_joined_span(
            document,
            span.start..content_end,
            block.source_range,
            document.revision(),
        )
        .expect("the whole span parses");
        let visible = 50_000..50_005;
        let visual =
            presented_block(BlockPresentationRequest {
                editor: &editor,
                block: &block,
                visible: &visible,
                joined: Some(&joined),
                list_projection: None,
                fence_height_projection: None,
                table_projection: None,
                forced_disclosure: None,
                line_height: DEFAULT_LINE_HEIGHT,
                disclosure_policy: DisclosurePolicy::Editing,
            })
            .expect("block presents");
        assert!(
            visual
                .lines
                .iter()
                .flat_map(|line| &line.style_runs)
                .any(|run| run.kind == hane_presentation::StyleKind::Bold),
            "a cached whole-span parse resolves the Strong construct even for a \
             window far from either of its markers"
        );
    }
}
