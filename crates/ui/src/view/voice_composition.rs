//! Voice composition (P1): recognized speech drawn as unconfirmed segments in
//! the body, committed one segment at a time.
//!
//! The segments live in the editor (`Editor::voice`), never in the document.
//! This file is the view's side: it splices the segments into the presented
//! lines so they lay out, wrap and paint with the surrounding text, lists them
//! in a strip below the body, and routes the keys (`Enter` confirms the shown
//! sentence, `Esc` discards the segment, as with an IME) when a segment has
//! the operation focus. A segment shows one sentence: the raw text, replaced
//! in place by the polished text once that arrives.
//!
//! Nothing here calls [`EditorView::after_input`] for speech that only
//! arrives, is polished or is discarded: that path starts the autosave, draft
//! and title timers, and those must run only for confirmed edits.

use super::*;
use hane_editor::{
    EndStatus, PolishMode, PolishResult, RawStatus, VoiceApply,
    VoiceEnvelope, VoiceError, VoiceEvent, VoiceReason, VoiceStats,
};
use hane_presentation::{VirtualInsert, splice_virtual_text};
use hane_voice::{Context as VoiceContext, Failure, Inbound, VoiceControl};
use std::sync::Arc;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash, Hasher};

/// Shown in the strip once the first `segment.raw` of a recording arrived.
const VOICE_RECORDING_STATUS: &str = "録音中…";

/// The fixed script the debug command feeds in.
const SCRIPT_LAST_SEQ: u64 = 4;

/// Most segment rows the strip lists.
const VOICE_STRIP_MAX_ROWS: usize = 8;
/// Fixed height of the header row and of every segment row. Each row holds
/// small ghost buttons, so the height is pinned explicitly (rather than left
/// to the buttons' intrinsic size) to make `voice_strip_reserved_height` match
/// the laid-out strip exactly.
const VOICE_STRIP_ROW_HEIGHT: f32 = 28.0;
/// `gap_1` between the header and the rows, and between rows.
const VOICE_STRIP_GAP: f32 = 4.0;
/// `py_1` above and below the content.
const VOICE_STRIP_PADDING_Y: f32 = 4.0;
/// `border_t_1`.
const VOICE_STRIP_BORDER: f32 = 1.0;

/// Total height of a visible strip listing `segments` segments:
/// border + 2 * py + header + (rows * (gap + row height)).
fn voice_strip_height(segments: usize) -> f32 {
    let rows = segments.min(VOICE_STRIP_MAX_ROWS) as f32;
    VOICE_STRIP_BORDER
        + VOICE_STRIP_PADDING_Y * 2.0
        + VOICE_STRIP_ROW_HEIGHT
        + rows * (VOICE_STRIP_GAP + VOICE_STRIP_ROW_HEIGHT)
}

fn script_events() -> Vec<VoiceEvent> {
    let raw = |seq: u64, text: &str, polish: PolishMode| VoiceEvent::SegmentRaw {
        seq,
        status: RawStatus::Ok {
            text: text.to_owned(),
            polish,
        },
    };
    vec![
        VoiceEvent::SessionStart,
        raw(1, "えーと、今日はいい天気ですね。", PolishMode::Pending),
        raw(2, "つぎのしょうです", PolishMode::Pending),
        VoiceEvent::SegmentPolished {
            seq: 2,
            result: PolishResult::Ok("次の章です。".to_owned()),
        },
        VoiceEvent::SegmentPolished {
            seq: 1,
            result: PolishResult::Ok("今日はいい天気ですね。".to_owned()),
        },
        raw(3, "Hello, voice composition.", PolishMode::Off),
        VoiceEvent::SegmentRaw {
            seq: 4,
            status: RawStatus::Silent,
        },
        VoiceEvent::SessionEnd {
            status: EndStatus::Completed,
            last_seq: SCRIPT_LAST_SEQ,
        },
    ]
}

/// A random 128-bit session id as 32 lowercase hex digits.
fn new_session_id() -> String {
    let state = RandomState::new();
    let part = |salt: u64| {
        let mut hasher = state.build_hasher();
        salt.hash(&mut hasher);
        std::process::id().hash(&mut hasher);
        hasher.finish()
    };
    format!("{:016x}{:016x}", part(1), part(2))
}

struct ScriptRun {
    session_id: String,
    next_event_no: u64,
    cursor: usize,
}

/// A recording Hane started on the engine and has not yet seen end.
struct EngineRun {
    session_id: String,
    /// `capture.stop` was sent: the remaining results are being drained.
    stopping: bool,
    /// The first `segment.raw` arrived: the strip shows the recording.
    receiving: bool,
}

/// The application's hook for the control channel that lets another process
/// (the standalone whisparrot) start and stop a recording. Implemented by the
/// app, which owns the channel; the view only says when it should listen.
pub trait VoiceChannelController: Send + Sync {
    /// Starts (`true`) or stops (`false`) listening. An error means the channel
    /// did not reach the requested state; its message must not contain secrets.
    fn set_listening(&self, listening: bool) -> Result<(), String>;
}

/// What a start / stop request from the control channel came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceToggle {
    /// A recording was started.
    Started,
    /// A running recording was asked to stop.
    Stopped,
    /// Nothing changed: the setting is off, there is no engine, the session is
    /// in transition, or leftovers of an earlier run still wait for review.
    Error,
}

#[derive(Default)]
pub(super) struct VoiceViewState {
    /// The control channel's switch, where the platform has one.
    channel: Option<Arc<dyn VoiceChannelController>>,
    /// The engine, or `None` where there is none (the debug script still runs).
    control: Option<Arc<dyn VoiceControl>>,
    /// The engine recording in progress, until its `session.end`.
    engine: Option<EngineRun>,
    /// The document the session belongs to: session id and generation.
    owner: Option<(SessionId, u64)>,
    /// The segment `Enter` / `Esc` act on. `None` leaves both keys to the body.
    pub(super) focus: Option<u64>,
    /// The document revision the focus was last given or confirmed at. A
    /// caret move leaves the revision alone and so keeps the focus; an edit
    /// changes it and hands the keys back to the body.
    focus_rev: Option<Revision>,
    /// The voice stamp each cached block was presented with.
    stamps: HashMap<BlockId, u64>,
    script: Option<ScriptRun>,
    /// A short message for the strip, e.g. why an operation did nothing.
    status: Option<String>,
    /// Record counts, kept across sessions (`reset` leaves them alone).
    stats: VoiceStats,
}

impl VoiceViewState {
    /// Forgets the presentation stamps of the blocks of a replaced document.
    pub(super) fn stamps_reset(&mut self) {
        self.stamps.clear();
    }

    pub(super) fn reset(&mut self) {
        self.focus = None;
        self.focus_rev = None;
        self.stamps.clear();
        self.script = None;
        self.status = None;
    }
}

/// What one pending segment looks like to the view.
struct SegmentView {
    seq: u64,
    offset: usize,
    text: String,
    /// The sentence the segment currently shows (without its separator).
    shown: String,
    /// Why the polish failed, when it did.
    polish_failure: Option<&'static str>,
}

impl EditorView {
    pub fn voice_composition_enabled(&self) -> bool {
        self.settings.voice_composition
    }

    /// Turns voice composition on or off. Turning it on switches the whisparrot
    /// link off (the two are chosen explicitly and never run together); turning
    /// it off drops every unconfirmed segment.
    pub(crate) fn set_voice_composition(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.settings.voice_composition == enabled {
            return;
        }
        self.settings.voice_composition = enabled;
        if enabled {
            if self.settings.whisparrot_link {
                self.set_whisparrot_link(false, cx);
            }
        } else {
            self.voice_cancel_everywhere();
        }
        self.voice_sync_channel();
        self.store_settings();
        cx.notify();
    }

    /// Installs the control channel's switch and brings it in step with the
    /// setting (listening only while voice composition is on).
    pub fn attach_voice_channel(&mut self, channel: Option<Arc<dyn VoiceChannelController>>) {
        self.voice.channel = channel;
        self.voice_sync_channel();
    }

    /// Makes the channel listen exactly while the setting is on. A failure is
    /// shown in the strip; the setting itself stays as the user chose it.
    fn voice_sync_channel(&mut self) {
        let Some(channel) = self.voice.channel.clone() else {
            return;
        };
        if let Err(message) = channel.set_listening(self.settings.voice_composition) {
            self.voice.status = Some(format!("音声の外部操作を切り替えられませんでした: {message}"));
        }
    }

    /// A start / stop request from the control channel. It takes exactly the
    /// path of `F7` ([`Self::voice_capture_toggle`]) and reports what that did.
    pub fn voice_channel_toggle(&mut self, cx: &mut Context<Self>) -> VoiceToggle {
        let before = self.voice.engine.as_ref().map(|run| run.stopping);
        self.voice_capture_toggle(cx);
        let after = self.voice.engine.as_ref().map(|run| run.stopping);
        voice_toggle_outcome(before, after)
    }

    /// Drops the session of the document that owns it and clears the view's
    /// share of the state.
    fn voice_cancel_everywhere(&mut self) {
        self.voice_cancel_everywhere_for(VoiceReason::Cancelled);
    }

    fn voice_cancel_everywhere_for(&mut self, reason: VoiceReason) {
        // A recording on the engine ends with the local session: the local side
        // stops listening now, the engine is told once.
        if let Some(run) = self.voice.engine.take()
            && let Some(control) = &self.voice.control
        {
            control.cancel(&run.session_id);
        }
        let owner = self.voice.owner.take().map(|(id, _)| id);
        if let Some(id) = owner
            && let Some(session) = self.sessions.get_mut(id)
        {
            session.editor_mut().voice_cancel_for(reason);
        }
        self.sessions.active_mut().editor_mut().voice_cancel_for(reason);
        self.voice_collect_records(owner);
        self.voice.reset();
    }

    /// Takes the diagnostic records of the editors a voice session may have
    /// run in, writes them out (session and segment numbers and reasons, never
    /// text) and adds them to the counts that last across sessions.
    fn voice_collect_records(&mut self, owner: Option<SessionId>) {
        let mut records = Vec::new();
        if let Some(id) = owner
            && let Some(session) = self.sessions.get_mut(id)
        {
            records.extend(session.editor_mut().voice_take_records());
        }
        records.extend(self.sessions.active_mut().editor_mut().voice_take_records());
        for record in &records {
            eprintln!("{}", record.line());
            self.voice.stats.add(record);
        }
    }

    /// The counts of voice records since Hane started, for failure trends.
    pub fn voice_stats(&self) -> &VoiceStats {
        &self.voice.stats
    }

    /// A document replaced the one on screen (tab switch, reload, folder
    /// change): an unconfirmed segment must not follow into another document.
    pub(super) fn voice_on_document_replaced(&mut self) {
        let Some((id, generation)) = self.voice.owner else {
            return;
        };
        let current = (
            self.sessions.active_id(),
            self.sessions.active().generation(),
        );
        if (id, generation) != current {
            self.voice_cancel_everywhere_for(VoiceReason::GenerationChanged);
        }
    }

    /// Gives the operation focus to `seq` (or takes it away) at the current
    /// revision of the document.
    fn voice_assign_focus(&mut self, seq: Option<u64>) {
        self.voice.focus = seq;
        self.voice.focus_rev = Some(self.sessions.active().editor().document().revision());
    }

    /// Called after every input. The focus survives a pure caret move (the
    /// click or arrow key that goes elsewhere and comes back), because
    /// `Enter` / `Esc` are taken only while the caret is where the speech is
    /// composed; an edit of the document hands the keys back to the body.
    pub(super) fn voice_focus_after_input(&mut self) {
        let revision = self.sessions.active().editor().document().revision();
        if self.voice.focus_rev != Some(revision) {
            self.voice.focus = None;
        }
        self.voice.focus_rev = Some(revision);
        // The end of an IME composition applies what was held and records it
        // inside the editor, outside the voice operations that collect. The
        // records are taken (not copied), so nothing is counted twice.
        self.voice_collect_records(self.voice.owner.map(|(id, _)| id));
    }

    pub(super) fn voice_sync_active(&mut self) {
        self.sessions.active_mut().editor_mut().voice_sync();
    }

    /// How much of the window height the voice strip's row currently takes
    /// below the body: zero while it is not shown (the same condition as
    /// `voice_strip_element`), otherwise its fixed layout height. Subtracted
    /// from `self.viewport_height` so scrolling and caret visibility treat the
    /// strip's top edge as the body's bottom. The strip sits under the body,
    /// so window-to-content y conversions are unaffected.
    pub(super) fn voice_strip_reserved_height(&self) -> f32 {
        if !self.settings.voice_composition {
            return 0.0;
        }
        let editor = self.sessions.active().editor();
        let active = editor.voice().is_some();
        if !active && editor.voice_notice().is_none() && self.voice.status.is_none() {
            return 0.0;
        }
        let segments = editor.voice().map_or(0, |voice| voice.segments().len());
        voice_strip_height(segments)
    }

    fn voice_segments(&self) -> Vec<SegmentView> {
        self.sessions
            .active()
            .editor()
            .voice()
            .map(|voice| {
                voice
                    .segments()
                    .iter()
                    .map(|segment| SegmentView {
                        seq: segment.seq,
                        offset: segment.offset(),
                        text: segment.display_text(),
                        shown: segment.shown().to_owned(),
                        polish_failure: segment.polish_failure_message(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Starts a session at the caret of the active document.
    pub fn voice_begin_session(&mut self, cx: &mut Context<Self>) -> Option<String> {
        if !self.settings.voice_composition || !self.body_editable() {
            return None;
        }
        let id = new_session_id();
        match self.sessions.active_mut().editor_mut().voice_begin(id.clone()) {
            Ok(()) => {
                let generation = self.sessions.active().generation();
                self.voice.owner = Some((self.sessions.active_id(), generation));
                self.voice.focus = None;
                self.voice.status = None;
                cx.notify();
                Some(id)
            }
            Err(_) => {
                // A finished session keeps its unconfirmed segments until they
                // are confirmed or discarded; say so and point at the first.
                let finished = self
                    .sessions
                    .active()
                    .editor()
                    .voice()
                    .is_some_and(|voice| !voice.is_recording());
                if finished {
                    self.voice.status = Some(
                        "前の音声入力の未確定分が残っています。確定または破棄してから開始してください"
                            .to_owned(),
                    );
                    let mut ordered = self.voice_segments();
                    ordered.sort_by_key(|segment| (segment.offset, segment.seq));
                    if let Some(first) = ordered.first() {
                        self.voice_assign_focus(Some(first.seq));
                    }
                    self.voice_after_display_change(cx);
                } else {
                    self.voice.status = Some("音声入力はすでに進行中です".to_owned());
                    cx.notify();
                }
                None
            }
        }
    }

    /// The internal receiving end: one engine event for the active document.
    /// Display only; nothing here touches saving.
    pub fn voice_apply_event(
        &mut self,
        envelope: VoiceEnvelope,
        cx: &mut Context<Self>,
    ) -> Result<VoiceApply, VoiceError> {
        let result = self.sessions.active_mut().editor_mut().voice_apply(envelope);
        self.voice_after_display_change(cx);
        self.voice_focus_on_arrival();
        result
    }

    /// Repaints after speech arrived, was polished or was dropped. The body
    /// text did not change, so this is not an edit.
    fn voice_after_display_change(&mut self, cx: &mut Context<Self>) {
        self.voice_collect_records(self.voice.owner.map(|(id, _)| id));
        if self.sessions.active().editor().voice().is_none() {
            self.voice.focus = None;
            self.voice.stamps.clear();
        } else if let Some(focus) = self.voice.focus
            && !self.voice_segments().iter().any(|s| s.seq == focus)
        {
            self.voice.focus = None;
        }
        self.resync_heights();
        cx.notify();
    }

    /// Speech that arrived while no segment has the operation focus gives it
    /// to the first segment in drawing order, so `Enter` / `Esc` work at once.
    /// Only arrivals do this: moving the focus past the last segment (`F9`)
    /// keeps handing the keys back to the body.
    fn voice_focus_on_arrival(&mut self) {
        if self.voice.focus.is_none() {
            let first = self.voice_next_after(None);
            self.voice_assign_focus(first);
        }
    }

    /// The focused segment when the caret sits where it is composed (within the stretch the session
    /// works on: its confirmed text, the anchor and the tail). Enter and
    /// Esc elsewhere (the caret moved to another paragraph) are plain editing.
    fn voice_caret_at_focus(&mut self) -> Option<u64> {
        self.voice_sync_active();
        let seq = self.voice.focus?;
        let editor = self.sessions.active().editor();
        let voice = editor.voice()?;
        let anchor = voice
            .segments()
            .iter()
            .find(|segment| segment.seq == seq)?
            .offset();
        let selection = editor.selection();
        let at = selection.active.0;
        (selection.range().is_empty() && voice.region_contains(anchor, at)).then_some(seq)
    }

    fn voice_after_commit(&mut self, next_focus: Option<u64>, cx: &mut Context<Self>) {
        // A commit changed the document: the ordinary after-edit work (save
        // timers, parse, find) runs for it, and clears the focus.
        self.after_input(cx);
        self.voice_assign_focus(next_focus);
        self.voice_after_display_change(cx);
    }

    /// The segment after `seq` in drawing order, or the first.
    fn voice_next_after(&self, seq: Option<u64>) -> Option<u64> {
        let mut ordered = self.voice_segments();
        ordered.sort_by_key(|segment| (segment.offset, segment.seq));
        let position = seq.and_then(|seq| ordered.iter().position(|segment| segment.seq == seq));
        let next = position.map_or(0, |index| index + 1);
        ordered.get(next).map(|segment| segment.seq)
    }

    /// Moves the operation focus to the next segment; past the last one it
    /// returns the keys to the body.
    pub fn voice_focus_next(&mut self, cx: &mut Context<Self>) {
        self.voice_sync_active();
        let next = self.voice_next_after(self.voice.focus);
        self.voice_assign_focus(next);
        cx.notify();
    }

    pub fn voice_set_focus(&mut self, seq: u64, cx: &mut Context<Self>) {
        self.voice_sync_active();
        if self.voice_segments().iter().any(|segment| segment.seq == seq) {
            self.voice_assign_focus(Some(seq));
            cx.notify();
        }
    }

    pub fn voice_focused(&self) -> Option<u64> {
        self.voice.focus
    }

    /// Commits the focused segment with the sentence it shows.
    pub fn voice_commit_focused(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(seq) = self.voice.focus else {
            return false;
        };
        self.voice_commit(seq, cx)
    }

    pub fn voice_commit(&mut self, seq: u64, cx: &mut Context<Self>) -> bool {
        if !self.body_editable() {
            return false;
        }
        let next = self.voice_next_after(Some(seq));
        let result = self.sessions.active_mut().editor_mut().voice_commit(seq);
        match result {
            Ok(()) => {
                self.voice_after_commit(next.filter(|next| *next != seq), cx);
                true
            }
            Err(_) => {
                self.voice_collect_records(self.voice.owner.map(|(id, _)| id));
                false
            }
        }
    }

    pub fn voice_discard(&mut self, seq: u64, cx: &mut Context<Self>) {
        let next = self.voice_next_after(Some(seq));
        if self.sessions.active_mut().editor_mut().voice_discard(seq).is_ok() {
            self.voice_assign_focus(next.filter(|next| *next != seq));
            self.voice_after_display_change(cx);
        }
    }

    /// Review: every segment in order, each with the sentence it shows.
    pub fn voice_commit_all(&mut self, cx: &mut Context<Self>) {
        if !self.body_editable() {
            return;
        }
        if self.sessions.active_mut().editor_mut().voice_commit_all().is_ok() {
            self.voice_after_commit(None, cx);
        }
    }

    pub fn voice_discard_all(&mut self, cx: &mut Context<Self>) {
        if self.sessions.active_mut().editor_mut().voice_discard_all().is_ok() {
            self.voice.focus = None;
            self.voice_after_display_change(cx);
        }
    }

    /// `Enter` with a focused segment: confirm the sentence it shows. Returns
    /// whether the key was taken; without a focused segment it belongs to the
    /// body.
    pub(crate) fn voice_handle_enter(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(seq) = self.voice_caret_at_focus() else {
            return false;
        };
        self.voice_commit(seq, cx);
        true
    }

    /// `Esc` with a focused segment: discard it.
    pub(crate) fn voice_handle_escape(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(seq) = self.voice_caret_at_focus() else {
            return false;
        };
        self.voice_discard(seq, cx);
        true
    }

    /// The debug command: sends the next event of the fixed script, starting a
    /// session first when none is running.
    pub fn voice_debug_step(&mut self, cx: &mut Context<Self>) {
        // The script is for development without an engine; it never mixes into
        // a recording that is running on one.
        if !self.settings.voice_composition || self.voice.engine.is_some() {
            return;
        }
        if self.voice.script.is_none() {
            let Some(session_id) = self.voice_begin_session(cx) else {
                return;
            };
            self.voice.script = Some(ScriptRun {
                session_id,
                next_event_no: 1,
                cursor: 0,
            });
        }
        let events = script_events();
        let Some(script) = self.voice.script.as_mut() else {
            return;
        };
        let Some(event) = events.get(script.cursor).cloned() else {
            self.voice.script = None;
            return;
        };
        let envelope = VoiceEnvelope {
            session_id: script.session_id.clone(),
            event_no: script.next_event_no,
            event,
        };
        script.next_event_no += 1;
        script.cursor += 1;
        if script.cursor >= events.len() {
            self.voice.script = None;
        }
        let _ = self.voice_apply_event(envelope, cx);
    }

    /// The debug command, all remaining steps at once.
    pub fn voice_debug_run(&mut self, cx: &mut Context<Self>) {
        for _ in 0..=script_events().len() {
            self.voice_debug_step(cx);
            if self.voice.script.is_none() {
                break;
            }
        }
    }

    /// Cancels the session (a recording on the engine, or the debug script).
    /// Confirmed text stays; everything unconfirmed is dropped.
    pub fn voice_debug_cancel(&mut self, cx: &mut Context<Self>) {
        self.voice_cancel_everywhere();
        self.voice_after_display_change(cx);
    }

    /// The explicit engine executable from the settings, when one is set.
    pub fn voice_engine_path(&self) -> Option<std::path::PathBuf> {
        self.settings.voice_engine_path.clone()
    }

    /// Installs the engine that recordings run on. Without one the setting
    /// still works with the debug script.
    pub fn attach_voice_control(&mut self, control: Option<Arc<dyn VoiceControl>>) {
        self.voice.control = control;
    }

    /// Whether a recording is running on the engine.
    pub fn voice_recording(&self) -> bool {
        self.voice.engine.is_some()
    }

    /// The text around the caret handed to the engine as a fixed snapshot when
    /// the user allowed it: up to 1,200 scalars before and 200 after, of the
    /// confirmed text only. No path, version, selection or whole document.
    fn voice_context(&mut self) -> Option<VoiceContext> {
        if !self.settings.voice_document_context {
            return None;
        }
        let editor = self.sessions.active().editor();
        let document = editor.document();
        let caret = editor.selection().active.0;
        let end = document.len_bytes().0;
        // Byte windows wide enough for the scalar limits. Only the far end of
        // each is arbitrary, so it is moved off the middle of a character.
        let before_start = caret.saturating_sub(1200 * 4);
        let before_window = (0..4)
            .filter(|skip| before_start + skip <= caret)
            .find_map(|skip| {
                document
                    .text(SourceRange::new(before_start + skip, caret))
                    .ok()
            })
            .unwrap_or_default();
        let after_stop = (caret + 200 * 4).min(end);
        let after_window = (0..4)
            .filter_map(|skip| after_stop.checked_sub(skip).filter(|stop| *stop >= caret))
            .find_map(|stop| document.text(SourceRange::new(caret, stop)).ok())
            .unwrap_or_default();
        let scalars: Vec<char> = before_window.chars().collect();
        let before: String = scalars[scalars.len().saturating_sub(1200)..].iter().collect();
        let after: String = after_window.chars().take(200).collect();
        (!before.is_empty() || !after.is_empty()).then_some(VoiceContext { before, after })
    }

    /// The recording command: starts recording at the caret, or stops a
    /// recording that is running (the remaining results still arrive).
    pub fn voice_capture_toggle(&mut self, cx: &mut Context<Self>) {
        if !self.settings.voice_composition {
            return;
        }
        let Some(control) = self.voice.control.clone() else {
            self.voice.status = Some("この環境には音声エンジンがありません".to_owned());
            cx.notify();
            return;
        };
        if let Some(run) = self.voice.engine.as_mut() {
            if !run.stopping {
                run.stopping = true;
                control.stop(&run.session_id);
                self.voice.status = Some("録音を停止しています…".to_owned());
                cx.notify();
            }
            return;
        }
        if self.voice.script.is_some() {
            self.voice.status = Some("デバッグ台本の実行中です。取消してから録音してください".to_owned());
            cx.notify();
            return;
        }
        let context = self.voice_context();
        let Some(session_id) = self.voice_begin_session(cx) else {
            return;
        };
        match control.begin(&session_id, context) {
            Ok(()) => {
                self.voice.engine = Some(EngineRun {
                    session_id,
                    stopping: false,
                    receiving: false,
                });
                self.voice.status = Some("音声エンジンを準備しています…".to_owned());
            }
            Err(reason) => {
                // Nothing was recorded: say why and where to go.
                self.voice_cancel_everywhere();
                self.voice.status = Some(reason);
            }
        }
        self.voice_after_display_change(cx);
    }

    /// One message from the engine link, in arrival order. Events are applied
    /// as display updates; a lost link cancels a recording that has not ended.
    pub fn voice_engine_inbound(&mut self, inbound: Inbound, cx: &mut Context<Self>) {
        match inbound {
            Inbound::Event(envelope) => {
                let ours = self
                    .voice
                    .engine
                    .as_ref()
                    .is_some_and(|run| run.session_id == envelope.session_id);
                if !ours {
                    // A recording that was cancelled here, or never started
                    // here: not taken into the current session.
                    return;
                }
                let session_id = envelope.session_id.clone();
                let started = matches!(envelope.event, VoiceEvent::SessionStart);
                let ends = matches!(envelope.event, VoiceEvent::SessionEnd { .. });
                let raw = matches!(envelope.event, VoiceEvent::SegmentRaw { .. });
                match self.voice_apply_event(envelope, cx) {
                    Ok(_) => {
                        if started {
                            self.voice.status = None;
                        }
                        if raw
                            && let Some(run) = self.voice.engine.as_mut()
                            && !run.receiving
                        {
                            // From the first segment.raw on, not after a fixed
                            // span: the strip says a recording is running.
                            run.receiving = true;
                            if !run.stopping {
                                self.voice.status = Some(VOICE_RECORDING_STATUS.to_owned());
                            }
                        }
                        if ends {
                            self.voice.engine = None;
                            if self.voice.status.as_deref() == Some(VOICE_RECORDING_STATUS) {
                                self.voice.status = None;
                            }
                        }
                        cx.notify();
                    }
                    Err(error) => {
                        // The editor already dropped the session. The recording
                        // is released and the connection closed.
                        self.voice.engine = None;
                        if let Some(control) = &self.voice.control {
                            control.cancel(&session_id);
                            control.disconnect();
                        }
                        self.voice.status = Some(match error {
                            VoiceError::Contract(_) => {
                                "音声エンジンが契約に違反したため、録音を取り消しました".to_owned()
                            }
                            _ => "音声入力を続けられなくなったため、録音を取り消しました".to_owned(),
                        });
                        self.voice_cancel_everywhere();
                        self.voice_after_display_change(cx);
                    }
                }
            }
            Inbound::Lost(failure) => self.voice_engine_lost(failure, cx),
        }
    }

    fn voice_engine_lost(&mut self, failure: Failure, cx: &mut Context<Self>) {
        let message = failure.message();
        if self.voice.engine.is_some() {
            // The recording did not reach its end: unconfirmed text is dropped,
            // what was confirmed stays.
            self.voice_cancel_everywhere();
        }
        // A review after a normal end continues without the engine.
        self.voice.status = Some(message);
        self.voice_after_display_change(cx);
    }

    /// Hash of every segment that falls in `range`, 0 when none does. A cached
    /// presentation of the block is reusable only while this is unchanged.
    pub(super) fn voice_block_stamp(&mut self, range: SourceRange) -> u64 {
        self.voice_sync_active();
        let doc_len = self.sessions.active().editor().document().len_bytes().0;
        let focus = self.voice.focus;
        let Some(voice) = self.sessions.active().editor().voice() else {
            return 0;
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut any = false;
        for segment in voice.segments() {
            if segment_in_block(segment.offset(), range, doc_len) {
                any = true;
                (
                    segment.seq,
                    segment.offset(),
                    segment.display_text(),
                    focus == Some(segment.seq),
                )
                    .hash(&mut hasher);
            }
        }
        if any { hasher.finish() | 1 } else { 0 }
    }

    pub(super) fn voice_stamp_matches(&self, id: BlockId, current: u64) -> bool {
        self.voice.stamps.get(&id).copied().unwrap_or(0) == current
    }

    pub(super) fn voice_record_stamp(&mut self, id: BlockId, stamp: u64) {
        if stamp == 0 {
            self.voice.stamps.remove(&id);
        } else {
            self.voice.stamps.insert(id, stamp);
        }
    }

    /// Draws the segments that fall in this block into its presented lines.
    pub(super) fn voice_inject(&mut self, range: SourceRange, visual: &mut VisualBlock) {
        let doc_len = self.sessions.active().editor().document().len_bytes().0;
        let focus = self.voice.focus;
        let mut segments: Vec<_> = self
            .voice_segments()
            .into_iter()
            .filter(|segment| segment_in_block(segment.offset, range, doc_len))
            .collect();
        if segments.is_empty() {
            return;
        }
        segments.sort_by_key(|segment| (segment.offset, segment.seq));
        let bounds: Vec<(usize, usize)> = visual
            .lines
            .iter()
            .map(|line| (line.source_range.start.0, line.source_range.end.0))
            .collect();
        for (index, line) in visual.lines.iter_mut().enumerate() {
            let inserts: Vec<VirtualInsert<'_>> = segments
                .iter()
                .filter(|segment| owning_line(&bounds, segment.offset) == Some(index))
                .map(|segment| VirtualInsert {
                    id: segment.seq,
                    source: SourceOffset(segment.offset),
                    text: &segment.text,
                    emphasized: focus == Some(segment.seq),
                })
                .collect();
            if !inserts.is_empty() {
                splice_virtual_text(line, &inserts);
            }
        }
    }
}

/// The line a caret at `offset` is drawn on: the line that starts at or before
/// it and ends after it, else the line that ends exactly there (a last line
/// without a terminator, or a range that leaves the terminator out).
/// What a toggle did, from the engine run's `stopping` flag (`None` when there
/// is no run) before and after it: a run appearing is a start, a running one
/// turning to stopping is a stop, anything else changed nothing.
fn voice_toggle_outcome(before: Option<bool>, after: Option<bool>) -> VoiceToggle {
    match (before, after) {
        (None, Some(false)) => VoiceToggle::Started,
        (Some(false), Some(true)) => VoiceToggle::Stopped,
        _ => VoiceToggle::Error,
    }
}

/// The strip's count of segments that gave no text, with the reason of the
/// latest one. Silent segments are not counted.
fn failed_label(failed: usize, reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!("認識できなかった区間 {failed} 件（{reason}）"),
        None => format!("認識できなかった区間 {failed} 件"),
    }
}

fn owning_line(bounds: &[(usize, usize)], offset: usize) -> Option<usize> {
    bounds
        .iter()
        .position(|&(start, end)| start <= offset && offset < end)
        .or_else(|| bounds.iter().rposition(|&(start, end)| start <= offset && offset == end))
}

fn segment_in_block(offset: usize, range: SourceRange, doc_len: usize) -> bool {
    offset >= range.start.0 && (offset < range.end.0 || (offset == range.end.0 && offset == doc_len))
}

impl EditorView {
    /// The strip below the body: every unconfirmed segment with the sentence
    /// it shows, and the operations. It is the reference display for segments
    /// the body cannot draw inline.
    pub(super) fn voice_strip_element(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.settings.voice_composition {
            return None;
        }
        self.voice_sync_active();
        let editor = self.sessions.active().editor();
        let notice = editor
            .voice_notice()
            .map(str::to_owned)
            .or_else(|| self.voice.status.clone());
        let (recording, failed) = editor
            .voice()
            .map(|voice| (voice.is_recording(), voice.failed_segments()))
            .unwrap_or_default();
        let failed_reason = editor
            .voice()
            .and_then(|voice| voice.last_failure())
            .map(|reason| reason.message());
        let mut segments = self.voice_segments();
        let active = self.sessions.active().editor().voice().is_some();
        if !active && notice.is_none() {
            return None;
        }
        segments.sort_by_key(|segment| (segment.offset, segment.seq));
        let theme = self.theme;
        let focus = self.voice.focus;
        let view = cx.entity();

        let state_label = if !active {
            "音声入力"
        } else if recording {
            "音声入力（受信中）"
        } else {
            "音声入力（確認中）"
        };
        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .h(px(VOICE_STRIP_ROW_HEIGHT))
            .child(div().font_weight(gpui::FontWeight::BOLD).child(state_label))
            .when(failed > 0, |el| {
                el.child(div().child(failed_label(failed, failed_reason)))
            })
            .children(notice.map(|notice| div().text_color(rgb(theme.quote_foreground)).child(notice)));
        if let Some(run) = &self.voice.engine {
            let stop = view.clone();
            let cancel = view.clone();
            if !run.stopping {
                header = header.child(
                    Button::new("voice-stop")
                        .label("録音を停止")
                        .small()
                        .ghost()
                        .on_click(move |_, _window, app| {
                            stop.update(app, |view, cx| view.voice_capture_toggle(cx));
                        }),
                );
            }
            header = header.child(
                Button::new("voice-cancel")
                    .label("取消")
                    .small()
                    .ghost()
                    .on_click(move |_, _window, app| {
                        cancel.update(app, |view, cx| view.voice_debug_cancel(cx));
                    }),
            );
        }
        if !segments.is_empty() {
            let all = view.clone();
            let none = view.clone();
            header = header
                .child(
                    Button::new("voice-commit-all")
                        .label("すべて確定")
                        .small()
                        .ghost()
                        .on_click(move |_, _window, app| {
                            all.update(app, |view, cx| view.voice_commit_all(cx));
                        }),
                )
                .child(
                    Button::new("voice-discard-all")
                        .label("すべて破棄")
                        .small()
                        .ghost()
                        .on_click(move |_, _window, app| {
                            none.update(app, |view, cx| view.voice_discard_all(cx));
                        }),
                );
        }

        let rows = segments.iter().take(VOICE_STRIP_MAX_ROWS).map(|segment| {
            let seq = segment.seq;
            let focused = focus == Some(seq);
            let label = match segment.polish_failure {
                Some(why) => format!("#{seq}  {}（整形できませんでした: {why}）", segment.shown),
                None => format!("#{seq}  {}", segment.shown),
            };
            let pick = view.clone();
            let chip = div()
                .id(("voice-segment", seq))
                .debug_selector(move || format!("voice-segment-{seq}"))
                .px_2()
                .rounded_sm()
                .cursor_pointer()
                .when(focused, |el| el.bg(rgb(theme.selection_background)))
                .child(label)
                .on_click(move |_, _window, app| {
                    pick.update(app, |view, cx| view.voice_set_focus(seq, cx));
                });
            let confirm = view.clone();
            let drop = view.clone();
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .h(px(VOICE_STRIP_ROW_HEIGHT))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(chip)
                        .child(
                            Button::new(("voice-confirm", seq))
                                .label("確定")
                                .small()
                                .ghost()
                                .on_click(move |_, _window, app| {
                                    confirm.update(app, |view, cx| {
                                        view.voice_commit(seq, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new(("voice-drop", seq))
                                .label("区間を破棄")
                                .small()
                                .ghost()
                                .on_click(move |_, _window, app| {
                                    drop.update(app, |view, cx| view.voice_discard(seq, cx));
                                }),
                        ),
                )
        });
        Some(
            div()
                .id("voice-strip")
                .debug_selector(|| "voice-strip".to_owned())
                .flex_none()
                .h(px(voice_strip_height(segments.len())))
                .overflow_hidden()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_1()
                .border_t_1()
                .border_color(rgb(theme.tab_bar_border))
                .bg(rgb(theme.header_background))
                .text_color(rgb(theme.header_foreground))
                .child(header)
                .children(rows)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{EntityInputHandler, MouseButton};
    use hane_session::DraftId;

    type TestView = gpui::Entity<EditorView>;
    type TestCx = gpui::VisualTestContext;

    const SESSION: &str = "0123456789abcdef0123456789abcdef";

    fn settle(cx: &mut TestCx) {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    fn open_view(
        cx: &mut gpui::TestAppContext,
        sessions: SessionSet,
        enabled: bool,
    ) -> (TestView, &mut TestCx) {
        let (view, cx) = cx.add_window_view(move |_, cx| {
            let mut view = EditorView::from_sessions(
                sessions,
                Arc::new(OsFileService),
                StateStores::memory(),
                cx,
            );
            view.settings.voice_composition = enabled;
            view
        });
        cx.simulate_resize(gpui::size(px(800.0), px(600.0)));
        settle(cx);
        (view, cx)
    }

    fn untitled<'a>(
        cx: &'a mut gpui::TestAppContext,
        source: &str,
        caret: usize,
    ) -> (TestView, &'a mut TestCx) {
        let (view, cx) = open_view(cx, SessionSet::with_untitled(source, "Untitled"), true);
        view.update(cx, |view, _| {
            view.editor_mut()
                .set_selection(Selection::caret(SourceOffset(caret)))
                .unwrap();
            view.editor_mut().voice_begin(SESSION).unwrap();
        });
        settle(cx);
        (view, cx)
    }

    struct Feed(u64);

    impl Feed {
        fn send(&mut self, view: &TestView, cx: &mut TestCx, event: VoiceEvent) {
            let envelope = VoiceEnvelope {
                session_id: SESSION.to_owned(),
                event_no: self.0,
                event,
            };
            self.0 += 1;
            view.update(cx, |view, cx| {
                view.voice_apply_event(envelope, cx).unwrap();
            });
            settle(cx);
        }

        fn start(&mut self, view: &TestView, cx: &mut TestCx) {
            self.send(view, cx, VoiceEvent::SessionStart);
        }

        fn raw(&mut self, view: &TestView, cx: &mut TestCx, seq: u64, text: &str) {
            self.send(
                view,
                cx,
                VoiceEvent::SegmentRaw {
                    seq,
                    status: RawStatus::Ok {
                        text: text.to_owned(),
                        polish: PolishMode::Pending,
                    },
                },
            );
        }

        fn polished(&mut self, view: &TestView, cx: &mut TestCx, seq: u64, text: &str) {
            self.send(
                view,
                cx,
                VoiceEvent::SegmentPolished {
                    seq,
                    result: PolishResult::Ok(text.to_owned()),
                },
            );
        }
    }

    fn text_of(view: &TestView, cx: &mut TestCx) -> String {
        view.read_with(cx, |view, _| view.editor().document().full_text())
    }

    fn doc_state(view: &TestView, cx: &mut TestCx) -> (Revision, String, bool, bool, bool) {
        view.read_with(cx, |view, _| {
            (
                view.editor().document().revision(),
                view.editor().document().full_text(),
                view.sessions.active().is_dirty(),
                view.editor().can_undo(),
                view.editor().can_redo(),
            )
        })
    }

    /// The presented text of every cached block line, as the renderer reads it.
    fn visual_lines(view: &TestView, cx: &mut TestCx) -> Vec<String> {
        view.read_with(cx, |view, _| {
            let mut blocks: Vec<_> = view.block_cache.values().collect();
            blocks.sort_by_key(|block| block.source_range.start);
            blocks
                .iter()
                .flat_map(|block| block.lines.iter().map(|line| line.visual_text.clone()))
                .collect()
        })
    }

    fn replace_in(view: &TestView, cx: &mut TestCx, range: Option<std::ops::Range<usize>>, text: &str) {
        cx.update(|window, app| {
            view.update(app, |view, cx| {
                view.replace_text_in_range(range, text, window, cx);
            });
        });
        settle(cx);
    }

    fn select(view: &TestView, cx: &mut TestCx, anchor: usize, active: usize) {
        view.update(cx, |view, _| {
            view.editor_mut()
                .set_selection(Selection {
                    anchor: SourceOffset(anchor),
                    active: SourceOffset(active),
                })
                .unwrap();
        });
    }

    fn undo(view: &TestView, cx: &mut TestCx) {
        view.update(cx, |view, cx| view.dispatch(EditorCommand::Undo, cx));
        settle(cx);
    }

    fn redo(view: &TestView, cx: &mut TestCx) {
        view.update(cx, |view, cx| view.dispatch(EditorCommand::Redo, cx));
        settle(cx);
    }

    fn pending_seqs(view: &TestView, cx: &mut TestCx) -> Vec<u64> {
        view.read_with(cx, |view, _| {
            view.voice_segments().iter().map(|segment| segment.seq).collect()
        })
    }

    #[test]
    fn strip_height_grows_per_row_and_caps_at_eight() {
        let header_only = voice_strip_height(0);
        assert_eq!(header_only, 1.0 + 8.0 + VOICE_STRIP_ROW_HEIGHT);
        assert_eq!(
            voice_strip_height(1) - header_only,
            VOICE_STRIP_GAP + VOICE_STRIP_ROW_HEIGHT
        );
        assert_eq!(voice_strip_height(8), voice_strip_height(20));
        assert!(voice_strip_height(8) > voice_strip_height(7));
    }

    #[gpui::test]
    fn the_strip_reserves_exactly_its_laid_out_height(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "", 0);
        // The helper has begun a session: the header-only strip is shown.
        view.read_with(cx, |view, _| {
            assert_eq!(view.voice_strip_reserved_height(), voice_strip_height(0));
        });
        let plain = view.read_with(cx, |view, _| {
            600.0 - view.theme.header_height - view.theme.footer_height
        });
        let mut feed = Feed(1);
        feed.start(&view, cx);
        for seq in 1..=10 {
            feed.raw(&view, cx, seq, "音声");
            let reserved = view.read_with(cx, |view, _| view.voice_strip_reserved_height());
            assert_eq!(reserved, voice_strip_height(seq as usize));
            let bounds = cx.debug_bounds("voice-strip").expect("strip is shown");
            assert_eq!(f32::from(bounds.size.height), reserved);
            let viewport = view.read_with(cx, |view, _| view.viewport_height);
            assert_eq!(viewport, plain - reserved);
            // The body ends where the strip begins.
            let body = cx.debug_bounds("editor-body");
            if let Some(body) = body {
                assert!(
                    (f32::from(body.bottom()) - f32::from(bounds.top())).abs() < 0.5,
                    "body bottom {:?} vs strip top {:?}",
                    body.bottom(),
                    bounds.top()
                );
            }
        }
    }

    #[gpui::test]
    fn the_reservation_is_zero_when_the_setting_is_off(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx, SessionSet::with_untitled("", "Untitled"), false);
        view.read_with(cx, |view, _| assert_eq!(view.voice_strip_reserved_height(), 0.0));
    }

    #[gpui::test]
    fn speech_is_drawn_inside_the_line_and_stays_out_of_the_document(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "前後の文", "前".len());
        let before = doc_state(&view, cx);
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        assert_eq!(visual_lines(&view, cx), ["前音声後の文"]);
        // Underlined like a composition: a marked-text run covers the piece.
        view.read_with(cx, |view, _| {
            let line = &view.block_cache.values().next().unwrap().lines[0];
            assert!(line.style_runs.iter().any(|run| run.kind == StyleKind::MarkedText
                && run.visual_range == hane_presentation::VisualRange::new(3, 9)));
        });
        assert_eq!(doc_state(&view, cx), before);
        assert!(!before.2, "a document with only speech on it is not dirty");
    }

    #[gpui::test]
    fn the_polished_text_replaces_the_shown_raw_text_in_place(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "", 0);
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "つぎのしょうです");
        // Even an empty document shows the segment in its (only) line, and the
        // strip lists it.
        assert_eq!(visual_lines(&view, cx), ["つぎのしょうです"]);
        assert!(cx.debug_bounds("voice-strip").is_some());
        feed.polished(&view, cx, 1, "次の章です。");
        view.read_with(cx, |view, _| {
            assert_eq!(view.voice_segments()[0].text, "次の章です。");
            assert_eq!(view.voice_segments()[0].shown, "次の章です。");
        });
        // One sentence only: the raw text is gone from the line.
        assert_eq!(visual_lines(&view, cx), ["次の章です。"]);
        assert_eq!(text_of(&view, cx), "");
    }

    #[gpui::test]
    fn the_caret_and_text_after_the_segment_follow_the_wider_line(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "あいうえお", "あい".len());
        view.update(cx, |view, cx| {
            view.editor_mut()
                .set_selection(Selection::caret(SourceOffset("あいうえ".len())))
                .unwrap();
            cx.notify();
        });
        settle(cx);
        let plain_x = view.read_with(cx, |view, _| view.caret_geometry().unwrap().x);
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        let shifted_x = view.read_with(cx, |view, _| view.caret_geometry().unwrap().x);
        assert!(
            shifted_x > plain_x + 10.0,
            "the caret after the segment moves right: {plain_x} -> {shifted_x}"
        );
        // A caret in front of the segment does not move.
        view.update(cx, |view, cx| {
            view.editor_mut()
                .set_selection(Selection::caret(SourceOffset("あい".len())))
                .unwrap();
            cx.notify();
        });
        settle(cx);
        let front_x = view.read_with(cx, |view, _| view.caret_geometry().unwrap().x);
        assert!(front_x < plain_x, "{front_x} < {plain_x}");
    }

    #[gpui::test]
    fn two_segments_commit_out_of_order_with_one_undo_each(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "", 0);
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "一つ目");
        feed.raw(&view, cx, 2, "二つ目");
        feed.polished(&view, cx, 2, "二つ目。");
        feed.polished(&view, cx, 1, "一つ目。");
        // Focus the second segment, then Enter confirms the sentence it shows.
        view.update(cx, |view, cx| {
            view.voice_set_focus(2, cx);
            assert!(view.voice_handle_enter(cx));
        });
        settle(cx);
        assert_eq!(text_of(&view, cx), "二つ目。");
        assert_eq!(pending_seqs(&view, cx), [1]);
        feed.raw(&view, cx, 3, "三つ目");
        feed.polished(&view, cx, 3, "三つ目。");
        // Esc on the first one discards it; nothing is written.
        view.update(cx, |view, cx| {
            view.voice_set_focus(1, cx);
            assert!(view.voice_handle_escape(cx));
        });
        settle(cx);
        assert_eq!(text_of(&view, cx), "二つ目。");
        assert_eq!(pending_seqs(&view, cx), [3]);
        view.update(cx, |view, cx| {
            view.voice_set_focus(3, cx);
            assert!(view.voice_handle_enter(cx));
        });
        settle(cx);
        assert_eq!(text_of(&view, cx), "二つ目。三つ目。");
        assert!(view.read_with(cx, |view, _| view.sessions.active().is_dirty()));
        undo(&view, cx);
        assert_eq!(text_of(&view, cx), "二つ目。");
        undo(&view, cx);
        assert_eq!(text_of(&view, cx), "");
        // Unconfirmed text did not come back with the Undo.
        assert!(pending_seqs(&view, cx).is_empty());
        redo(&view, cx);
        redo(&view, cx);
        assert_eq!(text_of(&view, cx), "二つ目。三つ目。");
        assert!(pending_seqs(&view, cx).is_empty());
    }

    #[gpui::test]
    fn a_polished_text_after_confirmation_is_dropped(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "", 0);
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "あ");
        view.update(cx, |view, cx| {
            view.voice_set_focus(1, cx);
            assert!(view.voice_handle_enter(cx));
        });
        feed.polished(&view, cx, 1, "亜");
        assert_eq!(text_of(&view, cx), "あ");
        assert!(pending_seqs(&view, cx).is_empty());
    }

    #[gpui::test]
    fn an_arriving_segment_takes_the_focus_so_enter_confirms_and_esc_discards(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = untitled(cx, "本文", "本文".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        view.read_with(cx, |view, _| assert_eq!(view.voice_focused(), Some(1)));
        view.update(cx, |view, cx| assert!(view.voice_handle_enter(cx)));
        assert_eq!(text_of(&view, cx), "本文音声");
        feed.raw(&view, cx, 2, "次");
        view.read_with(cx, |view, _| assert_eq!(view.voice_focused(), Some(2)));
        view.update(cx, |view, cx| assert!(view.voice_handle_escape(cx)));
        assert_eq!(text_of(&view, cx), "本文音声");
        assert!(pending_seqs(&view, cx).is_empty());
    }

    #[gpui::test]
    fn moving_the_caret_away_and_back_keeps_enter_and_escape_working(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = untitled(cx, "本文\n別段落", "本文".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        // The caret leaves through the real input path (arrow keys), which
        // runs `after_input`, and returns the same way.
        view.update(cx, |view, cx| {
            view.dispatch(EditorCommand::MoveDown { extend: false }, cx);
            assert_ne!(view.editor().selection().active.0, "本文".len());
            assert_eq!(view.voice_focused(), Some(1));
            assert!(!view.voice_handle_enter(cx));
            assert!(!view.voice_handle_escape(cx));
            view.dispatch(EditorCommand::MoveUp { extend: false }, cx);
        });
        select(&view, cx, "本文".len(), "本文".len());
        view.update(cx, |view, cx| {
            // A click re-enters `after_input` as well.
            view.after_input(cx);
            assert_eq!(view.voice_focused(), Some(1));
            assert!(view.voice_handle_enter(cx));
        });
        assert_eq!(text_of(&view, cx), "本文音声\n別段落");
        // The same for Esc after a second trip.
        feed.raw(&view, cx, 2, "次");
        view.update(cx, |view, cx| {
            view.dispatch(EditorCommand::MoveToEnd { extend: false }, cx);
            view.dispatch(EditorCommand::MoveToStart { extend: false }, cx);
        });
        select(&view, cx, "本文音声".len(), "本文音声".len());
        view.update(cx, |view, cx| assert!(view.voice_handle_escape(cx)));
        assert!(pending_seqs(&view, cx).is_empty());
        assert_eq!(text_of(&view, cx), "本文音声\n別段落");
        // An edit elsewhere still hands the keys back to the body.
        feed.raw(&view, cx, 3, "三");
        select(&view, cx, "本文音声\n別".len(), "本文音声\n別".len());
        view.update(cx, |view, cx| view.insert_text("X", cx));
        view.read_with(cx, |view, _| assert_eq!(view.voice_focused(), None));
    }

    #[gpui::test]
    fn enter_and_escape_return_to_the_body_when_the_caret_is_elsewhere_or_focus_passed_on(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = untitled(cx, "本文\n別段落", "本文".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        // The caret moves to another paragraph: the focus stays, the keys go back.
        select(&view, cx, "本文\n別".len(), "本文\n別".len());
        view.update(cx, |view, cx| {
            assert_eq!(view.voice_focused(), Some(1));
            assert!(!view.voice_handle_enter(cx));
            assert!(!view.voice_handle_escape(cx));
        });
        assert_eq!(pending_seqs(&view, cx), [1]);
        // Back at the composition position they act again.
        select(&view, cx, "本文".len(), "本文".len());
        view.update(cx, |view, cx| assert!(view.voice_handle_escape(cx)));
        assert!(pending_seqs(&view, cx).is_empty());
        // F9 past the last segment hands the keys back to the body.
        feed.raw(&view, cx, 2, "二");
        view.update(cx, |view, cx| {
            view.voice_focus_next(cx);
            assert_eq!(view.voice_focused(), None);
            assert!(!view.voice_handle_enter(cx));
            assert!(!view.voice_handle_escape(cx));
        });
        // Typing hands the keys back to the body as well.
        view.update(cx, |view, cx| view.voice_set_focus(2, cx));
        replace_in(&view, cx, None, "X");
        view.read_with(cx, |view, _| assert_eq!(view.voice_focused(), None));
        assert_eq!(pending_seqs(&view, cx), [2]);
    }

    #[gpui::test]
    fn editing_inside_a_segment_confirms_the_shown_text_then_applies_the_edit(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = untitled(cx, "前😀\r\n後", "前".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        feed.polished(&view, cx, 1, "整文");
        // Replace a selection that spans the segment's position.
        select(&view, cx, 0, "前😀".len());
        replace_in(&view, cx, None, "Z");
        assert_eq!(text_of(&view, cx), "Z\r\n後");
        assert!(pending_seqs(&view, cx).is_empty());
        undo(&view, cx);
        assert_eq!(text_of(&view, cx), "前整文😀\r\n後");
        undo(&view, cx);
        assert_eq!(text_of(&view, cx), "前😀\r\n後");
    }

    #[gpui::test]
    fn an_edit_outside_the_segment_leaves_it_and_follows_it(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "頭と尻", "頭と".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        select(&view, cx, 0, "頭".len());
        replace_in(&view, cx, None, "🙂🙂");
        assert_eq!(text_of(&view, cx), "🙂🙂と尻");
        assert_eq!(pending_seqs(&view, cx), [1]);
        assert_eq!(visual_lines(&view, cx), ["🙂🙂と音声尻"]);
        undo(&view, cx);
        assert_eq!(text_of(&view, cx), "頭と尻");
        assert_eq!(visual_lines(&view, cx), ["頭と音声尻"]);
    }

    #[gpui::test]
    fn speech_that_arrives_during_a_japanese_composition_waits_for_its_end(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = untitled(cx, "abc", "abc".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        // A composition in the same line, before the segment.
        cx.update(|window, app| {
            view.update(app, |view, cx| {
                view.replace_and_mark_text_in_range(Some(0..1), "か", None, window, cx);
            });
        });
        settle(cx);
        feed.raw(&view, cx, 2, "続き");
        assert_eq!(pending_seqs(&view, cx), [1], "the new segment is held back");
        view.read_with(cx, |view, _| {
            assert_eq!(view.editor().ime().unwrap().marked_text, "か");
            assert_eq!(view.editor().voice().unwrap().held_count(), 1);
        });
        // A commit during the composition waits as well.
        view.update(cx, |view, cx| {
            assert!(view.voice_commit(1, cx));
        });
        assert_eq!(text_of(&view, cx), "かbc");
        cx.update(|window, app| {
            view.update(app, |view, cx| view.unmark_text(window, cx));
        });
        settle(cx);
        assert_eq!(text_of(&view, cx), "かbc音声");
        assert_eq!(pending_seqs(&view, cx), [2]);
    }

    #[gpui::test]
    fn a_composition_that_starts_on_a_segment_confirms_it_first(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "abcd", "ab".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        cx.update(|window, app| {
            view.update(app, |view, cx| {
                // The OS range covers "bc", across the segment's position.
                view.replace_and_mark_text_in_range(Some(1..3), "か", None, window, cx);
            });
        });
        settle(cx);
        assert!(pending_seqs(&view, cx).is_empty());
        assert_eq!(text_of(&view, cx), "aかd");
    }

    #[gpui::test]
    fn only_confirmed_text_reaches_the_file_on_autosave_and_manual_save(
        cx: &mut gpui::TestAppContext,
    ) {
        let root = std::env::temp_dir().join(format!("hane-voice-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("note.md");
        std::fs::write(&path, "確定A\n").unwrap();
        let loaded = OsFileService.load(&path).unwrap();
        let (view, cx) = open_view(cx, SessionSet::with_loaded(loaded), true);
        view.update(cx, |view, _| {
            view.editor_mut()
                .set_selection(Selection::caret(SourceOffset("確定A".len())))
                .unwrap();
            view.editor_mut().voice_begin(SESSION).unwrap();
        });
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "未確定の音声");
        feed.polished(&view, cx, 1, "未確定の整文");
        // A confirmed edit elsewhere (C) is what autosave writes.
        select(&view, cx, "確定A\n".len(), "確定A\n".len());
        replace_in(&view, cx, None, "手編集C");
        cx.executor().advance_clock(Duration::from_millis(1_500));
        cx.run_until_parked();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved, "確定A\n手編集C");
        assert!(!saved.contains("未確定"));
        // The editor still holds the unconfirmed segment.
        assert_eq!(pending_seqs(&view, cx), [1]);
        // Confirm B, then a manual save writes it.
        view.update(cx, |view, cx| {
            assert!(view.voice_commit(1, cx));
            view.save_or_prompt(cx);
        });
        cx.run_until_parked();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("未確定の整文"));
        assert!(!saved.contains("未確定の音声"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[gpui::test]
    fn drafts_hold_only_confirmed_text(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("hane-voice-draft-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let work_folder = hane_session::OsWorkFolderScanner.scan(&root).unwrap();
        let (view, cx) = untitled(cx, "確定B", "確定B".len());
        let draft_id = DraftId::generate();
        view.update(cx, |view, _| {
            view.work_folder = Some(work_folder);
            let id = view.sessions.active_id();
            view.work_folder_drafts.insert(
                id,
                WorkFolderDraft {
                    draft_id,
                    target_directory: root.clone(),
                },
            );
        });
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "未確定の音声");
        view.update(cx, |view, _| view.flush_pending_drafts());
        let recovered = view.read_with(cx, |view, _| view.draft_store.recover(&root).unwrap());
        assert_eq!(recovered.drafts.len(), 1);
        assert_eq!(recovered.drafts[0].text, "確定B");
        // The update-restart flush reads the same text.
        view.read_with(cx, |view, _| {
            assert_eq!(view.flush_pending_drafts_checked(), Ok(1));
        });
        let recovered = view.read_with(cx, |view, _| view.draft_store.recover(&root).unwrap());
        assert_eq!(recovered.drafts[0].text, "確定B");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[gpui::test]
    fn arriving_discarding_and_polishing_start_no_save_timers_and_no_edit(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = untitled(cx, "確定", "確定".len());
        let before = doc_state(&view, cx);
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "あ");
        feed.raw(&view, cx, 2, "い");
        feed.polished(&view, cx, 1, "亜");
        view.update(cx, |view, cx| view.voice_discard(1, cx));
        view.update(cx, |view, cx| view.voice_discard_all(cx));
        settle(cx);
        assert_eq!(doc_state(&view, cx), before);
        assert!(!view.read_with(cx, |view, _| view.sessions.active().is_dirty()));
    }

    #[gpui::test]
    fn the_debug_script_walks_through_raw_polish_and_review(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx, SessionSet::with_untitled("", "Untitled"), true);
        for _ in 0..3 {
            view.update(cx, |view, cx| view.voice_debug_step(cx));
        }
        settle(cx);
        assert_eq!(pending_seqs(&view, cx), [1, 2]);
        view.update(cx, |view, cx| view.voice_debug_run(cx));
        settle(cx);
        assert_eq!(pending_seqs(&view, cx), [1, 2, 3]);
        view.read_with(cx, |view, _| {
            assert!(!view.editor().voice().unwrap().is_recording());
        });
        view.update(cx, |view, cx| view.voice_commit_all(cx));
        settle(cx);
        assert_eq!(
            text_of(&view, cx),
            "今日はいい天気ですね。次の章です。Hello, voice composition."
        );
        view.read_with(cx, |view, _| assert!(view.editor().voice().is_none()));
        undo(&view, cx);
        assert_eq!(text_of(&view, cx), "今日はいい天気ですね。次の章です。");
    }

    fn press(cx: &mut TestCx, keys: &str) {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    }

    fn caret_of(view: &TestView, cx: &mut TestCx) -> usize {
        view.read_with(cx, |view, _| view.editor().selection().active.0)
    }

    #[gpui::test]
    fn enter_confirms_after_the_whole_script_has_arrived_through_the_key_path(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(crate::actions::register_key_bindings);
        let (view, cx) = open_view(cx, SessionSet::with_untitled("", "Untitled"), true);
        // Focus the body the way a click into the document does, then drive
        // the whole script with F8 as on a real machine.
        let point = cx.debug_bounds("row-0-0").expect("first row painted").center();
        cx.simulate_mouse_down(point, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(point, MouseButton::Left, gpui::Modifiers::none());
        settle(cx);
        for _ in 0..8 {
            press(cx, "f8");
        }
        assert_eq!(pending_seqs(&view, cx), [1, 2, 3]);
        press(cx, "enter");
        assert_eq!(text_of(&view, cx), "今日はいい天気ですね。");
        assert_eq!(pending_seqs(&view, cx), [2, 3]);
        press(cx, "enter");
        assert_eq!(text_of(&view, cx), "今日はいい天気ですね。次の章です。");
        assert_eq!(pending_seqs(&view, cx), [3]);
        press(cx, "enter");
        assert_eq!(
            text_of(&view, cx),
            "今日はいい天気ですね。次の章です。Hello, voice composition."
        );
        assert!(pending_seqs(&view, cx).is_empty());
    }

    #[gpui::test]
    fn the_caret_lands_after_the_confirmed_sentence(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "前後", "前".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "あ");
        feed.raw(&view, cx, 2, "い");
        view.update(cx, |view, cx| assert!(view.voice_handle_enter(cx)));
        assert_eq!(text_of(&view, cx), "前あ後");
        assert_eq!(caret_of(&view, cx), "前あ".len());
        view.update(cx, |view, cx| assert!(view.voice_handle_enter(cx)));
        assert_eq!(text_of(&view, cx), "前あい後");
        assert_eq!(caret_of(&view, cx), "前あい".len());
        undo(&view, cx);
        assert_eq!(caret_of(&view, cx), "前あ".len());
        undo(&view, cx);
        assert_eq!(caret_of(&view, cx), "前".len());
        redo(&view, cx);
        assert_eq!(caret_of(&view, cx), "前あ".len());
    }

    #[gpui::test]
    fn commit_all_puts_the_caret_after_the_last_confirmed_sentence(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = untitled(cx, "前後", "前".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "あ");
        feed.raw(&view, cx, 2, "い");
        view.update(cx, |view, cx| view.voice_commit_all(cx));
        settle(cx);
        assert_eq!(text_of(&view, cx), "前あい後");
        assert_eq!(caret_of(&view, cx), "前あい".len());
    }

    #[gpui::test]
    fn a_new_run_is_refused_with_the_reason_and_focus_while_leftovers_remain(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = open_view(cx, SessionSet::with_untitled("", "Untitled"), true);
        view.update(cx, |view, cx| view.voice_debug_run(cx));
        settle(cx);
        assert_eq!(pending_seqs(&view, cx), [1, 2, 3]);
        view.update(cx, |view, cx| view.voice_debug_step(cx));
        settle(cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.voice_focused(), Some(1));
            assert_eq!(
                view.voice.status.as_deref(),
                Some("前の音声入力の未確定分が残っています。確定または破棄してから開始してください")
            );
        });
        assert_eq!(pending_seqs(&view, cx), [1, 2, 3]);
        // Once cleared, the next run starts.
        view.update(cx, |view, cx| view.voice_discard_all(cx));
        settle(cx);
        view.update(cx, |view, cx| view.voice_debug_step(cx));
        view.read_with(cx, |view, _| {
            assert!(view.editor().voice().unwrap().is_recording());
        });
    }

    #[gpui::test]
    fn a_recording_session_keeps_the_in_progress_message(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx, SessionSet::with_untitled("", "Untitled"), true);
        view.update(cx, |view, cx| view.voice_debug_step(cx));
        view.update(cx, |view, cx| {
            assert!(view.voice_begin_session(cx).is_none());
        });
        view.read_with(cx, |view, _| {
            assert_eq!(view.voice.status.as_deref(), Some("音声入力はすでに進行中です"));
            assert_eq!(view.voice_focused(), None);
        });
    }

    #[gpui::test]
    fn the_setting_is_off_by_default_and_turning_it_on_switches_the_link_off(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = open_view(cx, SessionSet::with_untitled("", "Untitled"), false);
        view.update(cx, |view, cx| {
            // Off: the debug command does nothing.
            view.voice_debug_step(cx);
            assert!(view.editor().voice().is_none());
            view.settings.whisparrot_link = true;
            view.set_voice_composition(true, cx);
            assert!(view.voice_composition_enabled());
            assert!(!view.settings.whisparrot_link);
            view.voice_debug_step(cx);
            assert!(view.editor().voice().is_some());
            view.set_voice_composition(false, cx);
            assert!(view.editor().voice().is_none());
        });
    }

    #[gpui::test]
    fn switching_documents_cancels_the_unconfirmed_segments(cx: &mut gpui::TestAppContext) {
        let (view, cx) = untitled(cx, "一枚目", "一枚目".len());
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        view.update(cx, |view, cx| {
            view.voice.owner = Some((view.sessions.active_id(), view.sessions.active().generation()));
            view.sessions.open_untitled("二枚目", "Untitled");
            view.on_document_replaced();
            cx.notify();
        });
        settle(cx);
        view.update(cx, |view, _| {
            assert!(view.editor().voice().is_none());
        });
    }

    // ---- the engine as the event source ----------------------------------

    /// Records what the editor asked of the engine, and answers `begin` as
    /// scripted. Stands in for the real engine: the events then come in through
    /// `voice_engine_inbound` exactly as the app's pump delivers them.
    #[derive(Default)]
    struct FakeControl {
        calls: std::sync::Mutex<Vec<String>>,
        contexts: std::sync::Mutex<Vec<Option<VoiceContext>>>,
        refuse: std::sync::Mutex<Option<String>>,
    }

    impl FakeControl {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl VoiceControl for FakeControl {
        fn begin(&self, session_id: &str, context: Option<VoiceContext>) -> Result<(), String> {
            if let Some(reason) = self.refuse.lock().unwrap().clone() {
                return Err(reason);
            }
            self.calls.lock().unwrap().push(format!("begin {session_id}"));
            self.contexts.lock().unwrap().push(context);
            Ok(())
        }

        fn stop(&self, session_id: &str) {
            self.calls.lock().unwrap().push(format!("stop {session_id}"));
        }

        fn cancel(&self, session_id: &str) {
            self.calls.lock().unwrap().push(format!("cancel {session_id}"));
        }

        fn disconnect(&self) {
            self.calls.lock().unwrap().push("disconnect".to_owned());
        }

        fn shutdown(&self) {
            self.calls.lock().unwrap().push("shutdown".to_owned());
        }
    }

    fn with_engine<'a>(
        cx: &'a mut gpui::TestAppContext,
        source: &str,
        caret: usize,
    ) -> (TestView, &'a mut TestCx, Arc<FakeControl>) {
        let (view, cx) = open_view(cx, SessionSet::with_untitled(source, "Untitled"), true);
        let control = Arc::new(FakeControl::default());
        view.update(cx, |view, _| {
            view.attach_voice_control(Some(control.clone()));
            view.editor_mut()
                .set_selection(Selection::caret(SourceOffset(caret)))
                .unwrap();
        });
        (view, cx, control)
    }

    fn toggle(view: &TestView, cx: &mut TestCx) {
        view.update(cx, |view, cx| view.voice_capture_toggle(cx));
        settle(cx);
    }

    fn session_of(view: &TestView, cx: &mut TestCx) -> String {
        view.read_with(cx, |view, _| {
            view.editor().voice().expect("a session").session_id().to_owned()
        })
    }

    fn inbound(view: &TestView, cx: &mut TestCx, session: &str, no: u64, event: VoiceEvent) {
        let envelope = VoiceEnvelope {
            session_id: session.to_owned(),
            event_no: no,
            event,
        };
        view.update(cx, |view, cx| view.voice_engine_inbound(Inbound::Event(envelope), cx));
        settle(cx);
    }

    fn lost(view: &TestView, cx: &mut TestCx, failure: Failure) {
        view.update(cx, |view, cx| view.voice_engine_inbound(Inbound::Lost(failure), cx));
        settle(cx);
    }

    fn status_of(view: &TestView, cx: &mut TestCx) -> Option<String> {
        view.read_with(cx, |view, _| {
            view.editor()
                .voice_notice()
                .map(str::to_owned)
                .or_else(|| view.voice.status.clone())
        })
    }

    #[gpui::test]
    fn the_recording_command_starts_stops_and_reviews_through_the_engine(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx, control) = with_engine(cx, "前文。", "前文。".len());
        toggle(&view, cx);
        let session = session_of(&view, cx);
        assert_eq!(control.calls(), [format!("begin {session}")]);
        assert!(view.read_with(cx, |view, _| view.voice_recording()));
        // Starting again while recording does not start another recording.
        view.update(cx, |view, cx| {
            view.voice_begin_session(cx);
        });
        assert_eq!(control.calls().len(), 1);

        inbound(&view, cx, &session, 1, VoiceEvent::SessionStart);
        inbound(
            &view,
            cx,
            &session,
            2,
            VoiceEvent::SegmentRaw {
                seq: 1,
                status: RawStatus::Ok {
                    text: "一つ目".into(),
                    polish: PolishMode::Off,
                },
            },
        );
        assert_eq!(visual_lines(&view, cx), ["前文。一つ目"]);
        assert_eq!(text_of(&view, cx), "前文。", "unconfirmed text is not in the document");

        // The command again stops the recording; the engine is told once.
        toggle(&view, cx);
        toggle(&view, cx);
        assert_eq!(control.calls(), [format!("begin {session}"), format!("stop {session}")]);
        inbound(
            &view,
            cx,
            &session,
            3,
            VoiceEvent::SessionEnd {
                status: EndStatus::Completed,
                last_seq: 1,
            },
        );
        // The review continues without the engine.
        assert!(!view.read_with(cx, |view, _| view.voice_recording()));
        view.update(cx, |view, cx| view.voice_commit_all(cx));
        settle(cx);
        assert_eq!(text_of(&view, cx), "前文。一つ目");
    }

    #[gpui::test]
    fn an_engine_that_cannot_be_used_records_nothing_and_says_why(cx: &mut gpui::TestAppContext) {
        let (view, cx, control) = with_engine(cx, "前文。", "前文。".len());
        *control.refuse.lock().unwrap() =
            Some("whisparrot が見つかりません。whisparrot をインストールまたは更新してください".into());
        toggle(&view, cx);
        view.read_with(cx, |view, _| {
            assert!(view.editor().voice().is_none(), "no session is left behind");
            assert!(!view.voice_recording());
        });
        assert!(status_of(&view, cx).unwrap().contains("インストール"));
        // Not even a cancel was sent: nothing was started.
        assert!(control.calls().is_empty());
        // Without an engine at all (no control attached) there is a reason too.
        view.update(cx, |view, _| view.attach_voice_control(None));
        toggle(&view, cx);
        assert!(status_of(&view, cx).unwrap().contains("音声エンジン"));
    }

    #[gpui::test]
    fn win_j_starts_and_stops_like_f7_only_while_the_setting_is_on(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::actions::register_key_bindings(cx);
            // The Windows build binds this itself; bind it here for any OS.
            cx.bind_keys(crate::actions::voice_composition_key_bindings());
        });
        let (view, cx, control) = with_engine(cx, "前文。", "前文。".len());
        cx.update(|window, app| {
            let handle = view.read(app).focus_handle(app);
            window.focus(&handle, app);
        });
        // Off: the key is bound to nothing, so nothing starts.
        view.update(cx, |view, cx| {
            view.settings.voice_composition = false;
            cx.notify();
        });
        settle(cx);
        cx.simulate_keystrokes("win-j");
        assert!(control.calls().is_empty());
        view.read_with(cx, |view, _| assert!(!view.voice_recording()));
        // On: it starts the recording, the same as F7, and stops it again.
        view.update(cx, |view, cx| {
            view.settings.voice_composition = true;
            cx.notify();
        });
        settle(cx);
        cx.simulate_keystrokes("win-j");
        settle(cx);
        view.read_with(cx, |view, _| assert!(view.voice_recording()));
        let started = control.calls().len();
        assert!(started > 0);
        cx.simulate_keystrokes("win-j");
        settle(cx);
        assert!(control.calls().len() > started, "the second press stops it");
        // F7 keeps working as before.
        view.update(cx, |view, cx| view.voice_debug_cancel(cx));
        settle(cx);
        view.read_with(cx, |view, _| assert!(!view.voice_recording()));
        cx.simulate_keystrokes("f7");
        settle(cx);
        view.read_with(cx, |view, _| assert!(view.voice_recording()));
    }

    #[derive(Default)]
    struct FakeChannel {
        switches: std::sync::Mutex<Vec<bool>>,
        fail: std::sync::Mutex<bool>,
    }

    impl VoiceChannelController for FakeChannel {
        fn set_listening(&self, listening: bool) -> Result<(), String> {
            self.switches.lock().unwrap().push(listening);
            if *self.fail.lock().unwrap() {
                Err("使用中です".to_owned())
            } else {
                Ok(())
            }
        }
    }

    fn channel_toggle(view: &TestView, cx: &mut TestCx) -> VoiceToggle {
        let result = view.update(cx, |view, cx| view.voice_channel_toggle(cx));
        settle(cx);
        result
    }

    #[gpui::test]
    fn the_control_channel_listens_only_while_the_setting_is_on(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx, SessionSet::with_untitled("", "Untitled"), false);
        let channel = Arc::new(FakeChannel::default());
        view.update(cx, |view, _| view.attach_voice_channel(Some(channel.clone())));
        assert_eq!(*channel.switches.lock().unwrap(), [false]);
        view.update(cx, |view, cx| view.set_voice_composition(true, cx));
        view.update(cx, |view, cx| view.set_voice_composition(false, cx));
        // A repeated value changes nothing and tells the channel nothing.
        view.update(cx, |view, cx| view.set_voice_composition(false, cx));
        assert_eq!(*channel.switches.lock().unwrap(), [false, true, false]);
        // Attaching while the setting is already on starts listening at once.
        view.update(cx, |view, cx| view.set_voice_composition(true, cx));
        let later = Arc::new(FakeChannel::default());
        view.update(cx, |view, _| view.attach_voice_channel(Some(later.clone())));
        assert_eq!(*later.switches.lock().unwrap(), [true]);
        // A channel that cannot switch is reported and leaves the setting alone.
        *later.fail.lock().unwrap() = true;
        view.update(cx, |view, cx| view.set_voice_composition(false, cx));
        view.read_with(cx, |view, _| {
            assert!(!view.voice_composition_enabled());
            assert!(view.voice.status.as_deref().unwrap().contains("使用中です"));
        });
    }

    #[gpui::test]
    fn a_channel_toggle_starts_and_stops_through_the_f7_path(cx: &mut gpui::TestAppContext) {
        let (view, cx, control) = with_engine(cx, "前文。", "前文。".len());
        // Setting off: nothing starts and it is reported as an error.
        view.update(cx, |view, cx| view.set_voice_composition(false, cx));
        assert_eq!(channel_toggle(&view, cx), VoiceToggle::Error);
        assert!(control.calls().is_empty());
        view.update(cx, |view, cx| view.set_voice_composition(true, cx));
        assert_eq!(channel_toggle(&view, cx), VoiceToggle::Started);
        view.read_with(cx, |view, _| assert!(view.voice_recording()));
        let session = session_of(&view, cx);
        assert_eq!(control.calls(), [format!("begin {session}")]);
        assert_eq!(channel_toggle(&view, cx), VoiceToggle::Stopped);
        assert_eq!(
            control.calls(),
            [format!("begin {session}"), format!("stop {session}")]
        );
        // The session is in transition (stop sent, results still draining):
        // a further request neither starts nor stops anything.
        assert_eq!(channel_toggle(&view, cx), VoiceToggle::Error);
        assert_eq!(control.calls().len(), 2);
    }

    #[gpui::test]
    fn a_channel_toggle_is_refused_like_f7_when_the_engine_cannot_be_used(
        cx: &mut gpui::TestAppContext,
    ) {
        // No engine at all.
        let (view, cx) = open_view(cx, SessionSet::with_untitled("", "Untitled"), true);
        assert_eq!(channel_toggle(&view, cx), VoiceToggle::Error);
    }

    #[gpui::test]
    fn a_channel_toggle_is_an_error_when_the_engine_refuses_to_begin(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx, control) = with_engine(cx, "前文。", "前文。".len());
        *control.refuse.lock().unwrap() = Some("エンジンがありません".to_owned());
        assert_eq!(channel_toggle(&view, cx), VoiceToggle::Error);
        view.read_with(cx, |view, _| assert!(!view.voice_recording()));
    }

    #[test]
    fn the_toggle_outcome_follows_the_engine_run() {
        assert_eq!(voice_toggle_outcome(None, Some(false)), VoiceToggle::Started);
        assert_eq!(voice_toggle_outcome(Some(false), Some(true)), VoiceToggle::Stopped);
        assert_eq!(voice_toggle_outcome(Some(true), Some(true)), VoiceToggle::Error);
        assert_eq!(voice_toggle_outcome(None, None), VoiceToggle::Error);
    }

    #[gpui::test]
    fn losing_the_engine_midway_drops_the_unconfirmed_and_keeps_the_confirmed(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx, control) = with_engine(cx, "前文。", "前文。".len());
        toggle(&view, cx);
        let session = session_of(&view, cx);
        inbound(&view, cx, &session, 1, VoiceEvent::SessionStart);
        for (no, seq, text) in [(2, 1, "確定する"), (3, 2, "消える")] {
            inbound(
                &view,
                cx,
                &session,
                no,
                VoiceEvent::SegmentRaw {
                    seq,
                    status: RawStatus::Ok {
                        text: text.into(),
                        polish: PolishMode::Off,
                    },
                },
            );
        }
        view.update(cx, |view, cx| {
            view.voice_commit(1, cx);
        });
        lost(&view, cx, Failure::Disconnected(Some(1)));
        view.read_with(cx, |view, _| {
            assert!(view.editor().voice().is_none());
            assert!(!view.voice_recording());
        });
        assert_eq!(text_of(&view, cx), "前文。確定する");
        assert!(status_of(&view, cx).unwrap().contains("音声エンジンが終了しました"));
        // The recording is released: a new one can start (a new launch).
        toggle(&view, cx);
        assert!(view.read_with(cx, |view, _| view.voice_recording()));
        assert_eq!(control.calls().iter().filter(|call| call.starts_with("begin")).count(), 2);
    }

    #[gpui::test]
    fn losing_the_engine_after_a_normal_end_keeps_the_review(cx: &mut gpui::TestAppContext) {
        let (view, cx, _control) = with_engine(cx, "", 0);
        toggle(&view, cx);
        let session = session_of(&view, cx);
        inbound(&view, cx, &session, 1, VoiceEvent::SessionStart);
        inbound(
            &view,
            cx,
            &session,
            2,
            VoiceEvent::SegmentRaw {
                seq: 1,
                status: RawStatus::Ok {
                    text: "残る".into(),
                    polish: PolishMode::Off,
                },
            },
        );
        inbound(
            &view,
            cx,
            &session,
            3,
            VoiceEvent::SessionEnd {
                status: EndStatus::Completed,
                last_seq: 1,
            },
        );
        lost(&view, cx, Failure::Disconnected(Some(0)));
        view.read_with(cx, |view, _| {
            assert_eq!(view.voice_segments().len(), 1, "the segment can still be reviewed");
        });
        view.update(cx, |view, cx| {
            view.voice_commit(1, cx);
        });
        settle(cx);
        assert_eq!(text_of(&view, cx), "残る");
    }

    #[gpui::test]
    fn a_broken_event_sequence_cancels_the_recording_and_closes_the_connection(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx, control) = with_engine(cx, "前文。", "前文。".len());
        toggle(&view, cx);
        let session = session_of(&view, cx);
        inbound(&view, cx, &session, 1, VoiceEvent::SessionStart);
        // A raw segment that skips seq 1.
        inbound(
            &view,
            cx,
            &session,
            2,
            VoiceEvent::SegmentRaw {
                seq: 2,
                status: RawStatus::Ok {
                    text: "飛んだ".into(),
                    polish: PolishMode::Off,
                },
            },
        );
        view.read_with(cx, |view, _| {
            assert!(view.editor().voice().is_none());
            assert!(!view.voice_recording());
        });
        let calls = control.calls();
        assert!(calls.contains(&format!("cancel {session}")), "{calls:?}");
        assert!(calls.contains(&"disconnect".to_owned()), "{calls:?}");
        assert_eq!(text_of(&view, cx), "前文。");
        assert!(status_of(&view, cx).is_some());
    }

    #[gpui::test]
    fn cancelling_closes_the_local_side_at_once_and_late_events_do_nothing(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx, control) = with_engine(cx, "前文。", "前文。".len());
        toggle(&view, cx);
        let session = session_of(&view, cx);
        inbound(&view, cx, &session, 1, VoiceEvent::SessionStart);
        view.update(cx, |view, cx| view.voice_debug_cancel(cx));
        view.update(cx, |view, cx| view.voice_debug_cancel(cx));
        assert_eq!(
            control.calls().iter().filter(|call| call.starts_with("cancel")).count(),
            1,
            "the engine is told once"
        );
        let before = doc_state(&view, cx);
        for (no, event) in [
            (
                2,
                VoiceEvent::SegmentRaw {
                    seq: 1,
                    status: RawStatus::Ok {
                        text: "遅れて届く".into(),
                        polish: PolishMode::Off,
                    },
                },
            ),
            (
                3,
                VoiceEvent::SessionEnd {
                    status: EndStatus::Cancelled,
                    last_seq: 1,
                },
            ),
        ] {
            inbound(&view, cx, &session, no, event);
        }
        view.read_with(cx, |view, _| assert!(view.editor().voice().is_none()));
        assert_eq!(doc_state(&view, cx), before);
        // Events of an id this window never issued are not taken in either.
        toggle(&view, cx);
        let current = session_of(&view, cx);
        inbound(&view, cx, &session, 1, VoiceEvent::SessionStart);
        view.read_with(cx, |view, _| {
            assert_eq!(view.editor().voice().unwrap().session_id(), current);
            assert!(!view.editor().voice().unwrap().is_resolved(1));
        });
    }

    #[gpui::test]
    fn the_debug_script_stays_for_use_without_an_engine(cx: &mut gpui::TestAppContext) {
        let (view, cx, control) = with_engine(cx, "", 0);
        // No recording: F8 steps the script as before.
        view.update(cx, |view, cx| view.voice_debug_step(cx));
        view.read_with(cx, |view, _| assert!(view.editor().voice().is_some()));
        // While the script runs, the recording command refuses to start.
        toggle(&view, cx);
        assert!(control.calls().is_empty());
        assert!(status_of(&view, cx).unwrap().contains("デバッグ台本"));
        // And a recording on the engine is not mixed with the script.
        view.update(cx, |view, cx| view.voice_debug_cancel(cx));
        toggle(&view, cx);
        let before = view.read_with(cx, |view, _| view.editor().voice().unwrap().segments().len());
        view.update(cx, |view, cx| view.voice_debug_step(cx));
        let after = view.read_with(cx, |view, _| view.editor().voice().unwrap().segments().len());
        assert_eq!(before, after);
    }

    /// What a run leaves: the lines drawn while unconfirmed, the segments
    /// shown, and the text after confirming everything.
    type Outcome = (Vec<String>, Vec<(u64, String)>, String);

    fn outcome_of(view: &TestView, cx: &mut TestCx) -> Outcome {
        let lines = visual_lines(view, cx);
        let shown = view.read_with(cx, |view, _| {
            view.voice_segments()
                .iter()
                .map(|segment| (segment.seq, segment.shown.clone()))
                .collect()
        });
        view.update(cx, |view, cx| view.voice_commit_all(cx));
        settle(cx);
        (lines, shown, text_of(view, cx))
    }

    #[gpui::test]
    fn the_script_through_the_engine_path_matches_the_debug_script(cx: &mut gpui::TestAppContext) {
        let direct = {
            let (view, cx, _control) = with_engine(cx, "前文。", "前文。".len());
            for _ in 0..script_events().len() {
                view.update(cx, |view, cx| view.voice_debug_step(cx));
            }
            settle(cx);
            outcome_of(&view, cx)
        };
        let engine = {
            let (view, cx, _control) = with_engine(cx, "前文。", "前文。".len());
            toggle(&view, cx);
            let session = session_of(&view, cx);
            for (index, event) in script_events().into_iter().enumerate() {
                inbound(&view, cx, &session, index as u64 + 1, event);
            }
            outcome_of(&view, cx)
        };
        assert_eq!(engine, direct);
        assert!(!direct.1.is_empty());
    }

    #[gpui::test]
    fn the_context_is_sent_only_when_allowed_and_is_cut_at_the_limits(
        cx: &mut gpui::TestAppContext,
    ) {
        let long: String = "あ".repeat(1500) + "ここ" + &"い".repeat(300);
        let caret = "あ".repeat(1500).len() + "ここ".len();
        let (view, cx, control) = with_engine(cx, &long, caret);
        toggle(&view, cx);
        assert_eq!(control.contexts.lock().unwrap().as_slice(), [None]);
        view.update(cx, |view, cx| view.voice_debug_cancel(cx));
        view.update(cx, |view, _| view.settings.voice_document_context = true);
        toggle(&view, cx);
        let sent = control.contexts.lock().unwrap().last().cloned().unwrap().unwrap();
        assert_eq!(sent.before.chars().count(), 1200);
        assert!(sent.before.ends_with("ここ"));
        assert_eq!(sent.after.chars().count(), 200);
        assert!(sent.after.chars().all(|c| c == 'い'));
        // Near the start and end of a short document the sides are just shorter.
        view.update(cx, |view, cx| view.voice_debug_cancel(cx));
        view.update(cx, |view, _| {
            view.editor_mut().set_selection(Selection::caret(SourceOffset(0))).unwrap();
        });
        toggle(&view, cx);
        let sent = control.contexts.lock().unwrap().last().cloned().unwrap().unwrap();
        assert!(sent.before.is_empty());
        assert_eq!(sent.after.chars().count(), 200);
    }

    #[test]
    fn the_failed_label_names_the_reason_when_there_is_one() {
        assert_eq!(failed_label(2, None), "認識できなかった区間 2 件");
        assert_eq!(
            failed_label(1, Some("処理に失敗しました")),
            "認識できなかった区間 1 件（処理に失敗しました）"
        );
    }

    #[gpui::test]
    fn a_failed_end_keeps_candidates_and_records_them_across_sessions(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = untitled(cx, "", 0);
        let mut feed = Feed(1);
        feed.start(&view, cx);
        feed.raw(&view, cx, 1, "音声");
        feed.send(
            &view,
            cx,
            VoiceEvent::SessionEnd {
                status: EndStatus::Failed {
                    code: "timeout".into(),
                },
                last_seq: 1,
            },
        );
        view.read_with(cx, |view, _| {
            assert_eq!(view.voice_segments().len(), 1);
            assert!(view.editor().voice_notice().unwrap().contains("回収期限"));
            assert_eq!(view.voice_stats().count("candidate_shown"), 1);
            assert_eq!(view.voice_stats().count("session_failed:timeout"), 1);
        });
        view.update(cx, |view, cx| assert!(view.voice_commit(1, cx)));
        view.read_with(cx, |view, _| {
            assert_eq!(view.voice_stats().count("commit_applied"), 1);
        });
        assert_eq!(text_of(&view, cx), "音声");
        // The counts stay when the next session starts.
        view.update(cx, |view, cx| view.voice_debug_cancel(cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.voice_stats().count("commit_applied"), 1);
        });
    }
}
