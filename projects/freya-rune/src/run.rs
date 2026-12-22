//! Bounded run presentation state for the trusted Rune shell.
//!
//! The bridge command thread translates transient [`RunEvent`] values from
//! `freya-runtime` into owned [`RunEventView`] presentation values before they
//! cross to the Rune UI thread. A [`RunPresentation`] is a bounded, read-only
//! snapshot of one app instance's most recent run: its [`RunId`], generic
//! [`RunState`], retained event views (oldest discarded when the window is
//! full), bounded accumulated stream text, lag counter and last steer receipt.
//! It carries no runtime lock, Lua state, plugin context or Rune element.
//!
//! The value is owned presentation data and never agent- or app-specific. The
//! runtime remains the authority for run lifecycle and input validation; this
//! module only bounds what the UI may retain and display.

use std::collections::VecDeque;
use std::fmt::Write as _;

use freya_runtime::{
    AppInstanceId, HostValue, ModelStreamLabel, RunEvent, RunEventKind, RunEventSequence, RunId,
    RunInputSequence, RunState, RunSteerReceipt,
};

/// Maximum number of transient run event views retained for display.
pub const MAX_RUN_PRESENTED_EVENTS: usize = 32;

/// Maximum UTF-8 byte length of one run event payload preview.
pub const MAX_RUN_EVENT_PREVIEW_BYTES: usize = 512;

/// Maximum UTF-8 byte length of accumulated stream text retained for display.
pub const MAX_RUN_STREAM_TEXT_BYTES: usize = 4096;

/// Maximum UTF-8 byte length of a host run command name.
pub const MAX_RUN_COMMAND_NAME_BYTES: usize = 256;

/// Maximum UTF-8 byte length of the host-owned steer draft submitted from the
/// shell.
pub const MAX_RUN_STEER_INPUT_BYTES: usize = 4096;

/// Maximum nesting depth accepted for one bounded run input [`HostValue`].
pub const MAX_RUN_INPUT_DEPTH: usize = 16;

/// Maximum entries accepted for one array or map in a bounded run input.
pub const MAX_RUN_INPUT_ITEMS: usize = 256;

/// Maximum UTF-8 byte length accepted for one string or map key in a bounded
/// run input.
pub const MAX_RUN_INPUT_STRING_BYTES: usize = 16_384;

/// One bounded transient run event as presented to frontend chrome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunEventView {
    sequence: RunEventSequence,
    kind: RunEventViewKind,
}

impl RunEventView {
    /// Creates an event view for one per-run published sequence.
    pub fn new(sequence: RunEventSequence, kind: RunEventViewKind) -> Self {
        Self { sequence, kind }
    }

    /// Returns the per-run publication sequence.
    pub const fn sequence(&self) -> RunEventSequence {
        self.sequence
    }

    /// Returns the generic event kind and bounded payload preview.
    pub const fn kind(&self) -> &RunEventViewKind {
        &self.kind
    }

    /// Returns a deterministic single-line label for host chrome.
    pub fn label(&self) -> String {
        match &self.kind {
            RunEventViewKind::State(state) => format!("state: {}", state.as_str()),
            RunEventViewKind::StreamChunk { stream, payload } => {
                if payload.is_empty() {
                    format!("stream {stream}:")
                } else {
                    format!("stream {stream}: {payload}")
                }
            }
            RunEventViewKind::ToolProgress { tool, payload } => {
                if payload.is_empty() {
                    format!("tool {tool}:")
                } else {
                    format!("tool {tool}: {payload}")
                }
            }
        }
    }
}

/// The generic category and bounded preview of one transient run event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEventViewKind {
    /// The run entered a generic lifecycle state.
    State(RunState),
    /// A bounded output chunk was published on a named transient stream.
    StreamChunk {
        /// Producer-defined stream label.
        stream: String,
        /// Bounded preview of the chunk payload.
        payload: String,
    },
    /// A bounded tool progress update was published.
    ToolProgress {
        /// Producer-defined tool name.
        tool: String,
        /// Bounded preview of the progress payload.
        payload: String,
    },
}

/// Owned presentation snapshot of the bridge's most recent run.
///
/// The bridge retains at most one run presentation per active app instance.
/// Stopping the instance, starting a new instance, starting a new run or
/// shutting down the bridge replaces or clears it. Events from another run or
/// instance are fenced before they can reach this value.
#[derive(Clone, Debug, PartialEq)]
pub struct RunPresentation {
    instance_id: AppInstanceId,
    run_id: RunId,
    state: RunState,
    events: VecDeque<RunEventView>,
    stream_text: String,
    lagged_sequences: u64,
    last_steer_receipt: Option<RunSteerReceipt>,
    closed: bool,
}

impl RunPresentation {
    pub(crate) fn start(instance_id: AppInstanceId, run_id: RunId) -> Self {
        Self {
            instance_id,
            run_id,
            state: RunState::Running,
            events: VecDeque::new(),
            stream_text: String::new(),
            lagged_sequences: 0,
            last_steer_receipt: None,
            closed: false,
        }
    }

    /// Returns the app instance that owns the presented run.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the presented run identity.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Returns the last generic lifecycle state of the run.
    pub const fn state(&self) -> RunState {
        self.state
    }

    /// Returns the retained transient event views, oldest first.
    pub fn events(&self) -> Vec<&RunEventView> {
        self.events.iter().collect()
    }

    /// Returns the retained event views as an owned list, oldest first.
    pub fn events_vec(&self) -> Vec<RunEventView> {
        self.events.iter().cloned().collect()
    }

    /// Returns the bounded accumulated text of string stream chunks.
    pub fn stream_text(&self) -> &str {
        &self.stream_text
    }

    /// Returns the total number of transient event sequences reported as
    /// dropped or skipped for this run.
    pub const fn lagged_sequences(&self) -> u64 {
        self.lagged_sequences
    }

    /// Returns whether any transient event sequences were reported as dropped.
    pub const fn is_lagged(&self) -> bool {
        self.lagged_sequences > 0
    }

    /// Returns the last accepted steer receipt, when a steer was forwarded for
    /// this run.
    pub fn last_steer_receipt(&self) -> Option<&RunSteerReceipt> {
        self.last_steer_receipt.as_ref()
    }

    /// Returns the sequence of the last accepted steer input, when known.
    pub fn last_steer_sequence(&self) -> Option<RunInputSequence> {
        self.last_steer_receipt
            .as_ref()
            .map(RunSteerReceipt::sequence)
    }

    /// Returns whether the runtime reported the transient event stream closed.
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns whether the presented run reached a terminal state.
    pub const fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }

    /// Returns whether a new run may replace this terminal presentation.
    pub const fn can_start_new_run(&self) -> bool {
        self.state.is_terminal()
    }

    /// Returns whether the presented run currently accepts steer input.
    pub const fn can_steer(&self) -> bool {
        matches!(self.state, RunState::Running) && !self.closed
    }

    /// Returns whether the presented run can still be cancelled.
    pub const fn can_cancel(&self) -> bool {
        matches!(self.state, RunState::Running | RunState::Cancelling) && !self.closed
    }

    pub(crate) fn apply_state(&mut self, state: RunState) -> bool {
        if self.state == state {
            return false;
        }
        self.state = state;
        true
    }

    pub(crate) fn push_view(&mut self, view: RunEventView) -> bool {
        if self.events.len() == MAX_RUN_PRESENTED_EVENTS {
            let _dropped = self.events.pop_front();
        }
        self.events.push_back(view);
        true
    }

    pub(crate) fn append_stream_text(&mut self, text: &str) -> bool {
        append_bounded_stream_text(&mut self.stream_text, text)
    }

    pub(crate) fn add_lagged(&mut self, skipped: u64) -> bool {
        if skipped == 0 {
            return false;
        }
        let next = self.lagged_sequences.saturating_add(skipped);
        if next == self.lagged_sequences {
            return false;
        }
        self.lagged_sequences = next;
        true
    }

    pub(crate) fn set_receipt(&mut self, receipt: RunSteerReceipt) -> bool {
        if self.last_steer_receipt.as_ref() == Some(&receipt) {
            return false;
        }
        self.last_steer_receipt = Some(receipt);
        true
    }

    pub(crate) fn mark_closed(&mut self) -> bool {
        if self.closed {
            return false;
        }
        self.closed = true;
        true
    }
}

/// One transient event translated for the presentation outbox.
pub(crate) struct RunEventEntry {
    view: RunEventView,
    stream_text: Option<String>,
}

impl RunEventEntry {
    pub(crate) fn from_event(event: &RunEvent) -> Self {
        let sequence = event.sequence();
        let (kind, stream_text) = match event.kind() {
            RunEventKind::State(state) => (RunEventViewKind::State(*state), None),
            RunEventKind::StreamChunk(chunk) => {
                let stream_text = if accumulates_stream_text(chunk.stream()) {
                    chunk.payload().as_str().map(str::to_owned)
                } else {
                    None
                };
                (
                    RunEventViewKind::StreamChunk {
                        stream: truncate_head(chunk.stream(), MAX_RUN_EVENT_PREVIEW_BYTES),
                        payload: host_value_preview(chunk.payload()),
                    },
                    stream_text,
                )
            }
            RunEventKind::ToolProgress(progress) => (
                RunEventViewKind::ToolProgress {
                    tool: truncate_head(progress.tool(), MAX_RUN_EVENT_PREVIEW_BYTES),
                    payload: host_value_preview(progress.payload()),
                },
                None,
            ),
        };
        Self {
            view: RunEventView::new(sequence, kind),
            stream_text,
        }
    }

    pub(crate) fn into_parts(self) -> (RunEventView, Option<String>) {
        (self.view, self.stream_text)
    }
}

/// Returns whether a run command name is non-empty and within the host bound.
pub(crate) fn validate_run_command(command: &str) -> bool {
    !command.is_empty() && command.len() <= MAX_RUN_COMMAND_NAME_BYTES
}

/// Returns whether a host run input value is within the bounded presentation
/// limits.
pub(crate) fn validate_run_input(input: &HostValue) -> bool {
    validate_value(input, 0)
}

/// Returns whether a string stream chunk contributes to the bounded stream
/// text accumulation.
///
/// Runtime model streaming uses the closed [`ModelStreamLabel`] vocabulary;
/// its control labels (`start`, `end`, `usage`, `part_end` and `tool_call`)
/// carry metadata rather than visible text, so they are retained as event
/// views without entering the accumulated text. Other producer-defined stream
/// chunks with string payloads accumulate.
fn accumulates_stream_text(stream: &str) -> bool {
    let metadata = [
        ModelStreamLabel::Start,
        ModelStreamLabel::End,
        ModelStreamLabel::Usage,
        ModelStreamLabel::PartEnd,
        ModelStreamLabel::ToolCall,
    ];
    !metadata.iter().any(|label| label.as_str() == stream)
}

fn validate_value(value: &HostValue, depth: usize) -> bool {
    match value {
        HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => {
            depth <= MAX_RUN_INPUT_DEPTH
        }
        HostValue::Float(number) => depth <= MAX_RUN_INPUT_DEPTH && number.is_finite(),
        HostValue::String(text) => {
            depth <= MAX_RUN_INPUT_DEPTH && text.len() <= MAX_RUN_INPUT_STRING_BYTES
        }
        HostValue::Array(items) => {
            depth < MAX_RUN_INPUT_DEPTH
                && items.len() <= MAX_RUN_INPUT_ITEMS
                && items.iter().all(|item| validate_value(item, depth + 1))
        }
        HostValue::Map(entries) => {
            depth < MAX_RUN_INPUT_DEPTH
                && entries.len() <= MAX_RUN_INPUT_ITEMS
                && entries.iter().all(|(key, item)| {
                    key.len() <= MAX_RUN_INPUT_STRING_BYTES && validate_value(item, depth + 1)
                })
        }
    }
}

fn host_value_preview(value: &HostValue) -> String {
    match value {
        HostValue::String(text) => truncate_head(text, MAX_RUN_EVENT_PREVIEW_BYTES),
        other => {
            let mut rendered = String::new();
            render_value(other, &mut rendered, 0);
            truncate_head(&rendered, MAX_RUN_EVENT_PREVIEW_BYTES)
        }
    }
}

fn render_value(value: &HostValue, out: &mut String, depth: usize) {
    if out.len() >= MAX_RUN_EVENT_PREVIEW_BYTES || depth > 4 {
        return;
    }
    match value {
        HostValue::Null => out.push_str("null"),
        HostValue::Bool(true) => out.push_str("true"),
        HostValue::Bool(false) => out.push_str("false"),
        HostValue::Integer(number) => {
            let _written = write!(out, "{number}");
        }
        HostValue::Float(number) => {
            let _written = write!(out, "{number}");
        }
        HostValue::String(text) => {
            let remaining = MAX_RUN_EVENT_PREVIEW_BYTES.saturating_sub(out.len());
            out.push('"');
            out.push_str(&truncate_head(text, remaining.saturating_sub(2)));
            out.push('"');
        }
        HostValue::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                render_value(item, out, depth + 1);
                if out.len() >= MAX_RUN_EVENT_PREVIEW_BYTES {
                    break;
                }
            }
            out.push(']');
        }
        HostValue::Map(entries) => {
            out.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                let _written = write!(out, "\"{key}\":");
                render_value(item, out, depth + 1);
                if out.len() >= MAX_RUN_EVENT_PREVIEW_BYTES {
                    break;
                }
            }
            out.push('}');
        }
    }
}

/// Appends stream text while retaining only the bounded tail.
pub(crate) fn append_bounded_stream_text(target: &mut String, text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let combined = format!("{target}{text}");
    let next = truncate_tail(&combined, MAX_RUN_STREAM_TEXT_BYTES);
    if next == *target {
        return false;
    }
    *target = next;
    true
}

fn truncate_head(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text[..boundary].to_owned()
}

fn truncate_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut boundary = text.len() - max_bytes;
    while boundary < text.len() && !text.is_char_boundary(boundary) {
        boundary += 1;
    }
    text[boundary..].to_owned()
}

#[cfg(test)]
mod tests {
    use freya_runtime::{
        RunEvent, RunEventKind, RunEventSequence, RunInputSequence, RunStreamChunk, RunToolProgress,
    };

    use super::*;

    fn sequence(value: u64) -> RunEventSequence {
        match RunEventSequence::new(value) {
            Some(sequence) => sequence,
            None => panic!("the test run event sequence must be non-zero"),
        }
    }

    fn chunk_event(value: u64, text: &str) -> RunEvent {
        let kind = match RunStreamChunk::new("output", HostValue::String(text.to_owned())) {
            Ok(chunk) => RunEventKind::StreamChunk(chunk),
            Err(error) => panic!("the test chunk must be valid: {error}"),
        };
        RunEvent::new(
            RunId::for_test(1),
            AppInstanceId::for_test(1),
            sequence(value),
            kind,
        )
    }

    #[test]
    fn run_event_views_keep_bounded_previews_and_labels() {
        let event = chunk_event(2, "hello");
        let entry = RunEventEntry::from_event(&event);
        let (view, text) = entry.into_parts();
        assert_eq!(view.label(), "stream output: hello");
        assert_eq!(text.as_deref(), Some("hello"));

        let long = "a".repeat(MAX_RUN_EVENT_PREVIEW_BYTES + 20);
        let entry = RunEventEntry::from_event(&chunk_event(3, &long));
        let (view, text) = entry.into_parts();
        match view.kind() {
            RunEventViewKind::StreamChunk { stream, payload } => {
                assert_eq!(stream, "output");
                assert_eq!(payload.len(), MAX_RUN_EVENT_PREVIEW_BYTES);
            }
            other => panic!("expected a stream chunk view, got {other:?}"),
        }
        assert_eq!(
            text.map(|text| text.len()),
            Some(MAX_RUN_EVENT_PREVIEW_BYTES + 20),
            "raw stream text accumulation keeps the untruncated chunk for bounded tail retention"
        );

        let progress = match RunToolProgress::new(
            "search",
            HostValue::map([("index".to_owned(), HostValue::Integer(3))]),
        ) {
            Ok(progress) => progress,
            Err(error) => panic!("the test progress must be valid: {error}"),
        };
        let event = RunEvent::new(
            RunId::for_test(1),
            AppInstanceId::for_test(1),
            sequence(4),
            RunEventKind::ToolProgress(progress),
        );
        let entry = RunEventEntry::from_event(&event);
        let (view, text) = entry.into_parts();
        assert_eq!(view.label(), "tool search: {\"index\":3}");
        assert_eq!(text, None);
    }

    #[test]
    fn run_presentation_bounds_events_and_stream_text_and_tracks_lag_and_receipt() {
        let instance = AppInstanceId::for_test(1);
        let run_id = RunId::for_test(1);
        let mut run = RunPresentation::start(instance, run_id.clone());
        for index in 0..(MAX_RUN_PRESENTED_EVENTS as u64 + 2) {
            let chunk = "abcdefghij".repeat(80);
            let entry = RunEventEntry::from_event(&chunk_event(index + 1, &chunk));
            let _changed = run.push_view(entry.into_parts().0);
            let _changed = run.append_stream_text(&chunk);
        }
        assert_eq!(run.events().len(), MAX_RUN_PRESENTED_EVENTS);
        assert_eq!(
            run.events().first().map(|event| event.sequence().get()),
            Some(3)
        );
        assert_eq!(run.stream_text().len(), MAX_RUN_STREAM_TEXT_BYTES);
        assert!(run.stream_text().ends_with("abcdefghij"));
        assert!(run.can_steer());
        assert!(run.can_cancel());
        assert!(run.add_lagged(4));
        assert_eq!(run.lagged_sequences(), 4);
        assert!(run.is_lagged());
        let receipt = RunSteerReceipt::new(run_id, RunInputSequence::FIRST);
        assert!(run.set_receipt(receipt.clone()));
        assert_eq!(run.last_steer_sequence(), Some(RunInputSequence::FIRST));
        assert_eq!(run.last_steer_receipt(), Some(&receipt));
        assert!(run.apply_state(RunState::Completed));
        assert!(run.is_terminal());
        assert!(run.can_start_new_run());
        assert!(!run.can_steer());
        assert!(!run.can_cancel());
        assert!(run.mark_closed());
        assert!(run.is_closed());
    }

    #[test]
    fn run_input_validation_enforces_depth_items_and_string_bounds() {
        assert!(validate_run_command("run"));
        assert!(!validate_run_command(""));
        assert!(!validate_run_command(
            &"a".repeat(MAX_RUN_COMMAND_NAME_BYTES + 1)
        ));
        assert!(validate_run_input(&HostValue::Null));
        assert!(validate_run_input(&HostValue::String("ok".to_owned())));
        assert!(!validate_run_input(&HostValue::Float(f64::NAN)));
        assert!(!validate_run_input(&HostValue::String(
            "a".repeat(MAX_RUN_INPUT_STRING_BYTES + 1)
        )));
        let too_many = HostValue::Array(vec![HostValue::Null; MAX_RUN_INPUT_ITEMS + 1]);
        assert!(!validate_run_input(&too_many));
        let mut nested = HostValue::Null;
        for _ in 0..=MAX_RUN_INPUT_DEPTH {
            nested = HostValue::Array(vec![nested]);
        }
        assert!(!validate_run_input(&nested));
    }
}
