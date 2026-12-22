//! Versioned (`run/v1`) run interaction protocol data types.
//!
//! This module defines the owned, application-independent contract for
//! interacting with a running [`RunId`]: a protocol version marker, generic
//! [`RunState`] values, cooperative steer input requests, receipts and
//! dequeued [`RunInput`] values with per-run [`RunInputSequence`] numbers, and
//! transient [`RunEvent`] values with per-run [`RunEventSequence`] numbers.
//! Every value is plain owned Rust data: no Rune, DOM, GPU, window or Lua state
//! type appears here, and no serialization dependency is required.
//!
//! Run input semantics and agent policy belong to the Lua plugin that owns the
//! run. The runtime provides only the generic transport primitives: a bounded
//! per-run FIFO steer input queue, per-run monotonic sequences and a transient
//! live event stream. Accepted input is queued for cooperative delivery at a
//! safe boundary without preempting Lua execution or an in-flight host call;
//! acceptance does not mean the plugin has observed or acted on the input.
//! Requests for an unknown or foreign run, a run that is cancelling or
//! terminal, or a full queue are rejected with
//! [`RuntimeErrorCode::RunInputRejected`].
//!
//! Run events are transient stream data. Token deltas and output chunks are
//! never durable EventLog facts; complete messages, tool calls and results,
//! workflow transitions and run status changes belong to the durable
//! `eventlog/v1` runtime service.
//!
//! The runtime per-run bounded steer input queue, [`RuntimeHandle::steer_run`],
//! [`RuntimeHandle::take_run_input`] and [`RuntimeHandle::take_run_input_for_context`]
//! are implemented in `freya-runtime`; queued input is bounded by the runtime
//! value limits and the per-run queue capacity. The bounded transient run
//! event stream, [`RuntimeHandle::emit_run_event`] and
//! [`RuntimeHandle::subscribe_run_events`] are implemented as well: each run
//! stream assigns per-run [`RunEventSequence`] numbers from `FIRST`, keeps a
//! bounded history ring with explicit lag reporting for slow subscribers and
//! closes after the terminal lifecycle state. The immutable Lua `freya.run`
//! identity and cooperative `take_input` SDK, runtime model streaming into the
//! active run's transient event stream and the Rune host run controls are
//! implemented; Lua `RunEvent` consumption/emission, a Lua start-run API, the
//! Lua model streaming SDK and tool streaming integration remain later
//! milestones.
//!
//! [`RuntimeHandle::steer_run`]: crate::RuntimeHandle::steer_run
//! [`RuntimeHandle::emit_run_event`]: crate::RuntimeHandle::emit_run_event
//! [`RuntimeHandle::subscribe_run_events`]: crate::RuntimeHandle::subscribe_run_events
//! [`RuntimeHandle::take_run_input`]: crate::RuntimeHandle::take_run_input
//! [`RuntimeHandle::take_run_input_for_context`]: crate::RuntimeHandle::take_run_input_for_context

use std::fmt;

use freya_lua_host::HostValue;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::{AppInstanceId, RunId};

/// Version of the run interaction protocol carried by receipts and events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RunProtocolVersion {
    /// Version 1, spelled `run/v1` in diagnostics and documentation.
    V1,
}

impl RunProtocolVersion {
    /// The protocol version the runtime currently implements.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable protocol spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "run/v1",
        }
    }
}

impl fmt::Display for RunProtocolVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The generic lifecycle state of a run.
///
/// These states describe only runtime supervision: execution, cancellation
/// request, normal completion, failure and cancellation. The runtime never
/// assigns agent-specific phases such as planning, retrieval or tool
/// selection; an app or plugin that needs those represents them in its own
/// data or event payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RunState {
    /// The run is executing and accepts steer input.
    Running,
    /// Cancellation was requested and the run is winding down.
    Cancelling,
    /// The run finished normally.
    Completed,
    /// The run ended with an error.
    Failed,
    /// The run ended because it was cancelled.
    Cancelled,
}

impl RunState {
    /// Returns the stable lowercase state spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Returns whether this state is terminal and accepts no further input.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

impl fmt::Display for RunState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Per-run monotonic sequence assigned to one accepted steer input.
///
/// The runtime assigns one sequence per run in acceptance order, starting at
/// [`RunInputSequence::FIRST`]. Sequences strictly increase within one run,
/// are never reused and have no meaning across runs. Zero is reserved and
/// [`RunInputSequence::new`] rejects it, so a value always denotes a real
/// accepted input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunInputSequence(u64);

impl RunInputSequence {
    /// The sequence assigned to the first input accepted for a run.
    pub const FIRST: Self = Self(1);

    /// Creates a sequence from a non-zero number.
    ///
    /// Returns `None` when `value` is zero.
    pub const fn new(value: u64) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the numeric sequence.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the next sequence in the same run's input order, or `None` when
    /// the sequence space is exhausted.
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

/// Per-run monotonic sequence assigned to one transient run event.
///
/// The runtime assigns one sequence per run in publication order, starting at
/// [`RunEventSequence::FIRST`]. Subscribers order and deduplicate events by
/// this sequence within one run and treat gaps as dropped transient updates.
/// Zero is reserved and [`RunEventSequence::new`] rejects it; sequences have
/// no meaning across runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunEventSequence(u64);

impl RunEventSequence {
    /// The sequence assigned to the first event published for a run.
    pub const FIRST: Self = Self(1);

    /// Creates a sequence from a non-zero number.
    ///
    /// Returns `None` when `value` is zero.
    pub const fn new(value: u64) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the numeric sequence.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the next sequence in the same run's event order, or `None` when
    /// the sequence space is exhausted.
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

/// A request to queue steer input for one run.
///
/// `input` is bounded [`HostValue`] data whose meaning belongs to the Lua
/// plugin that owns the run; the runtime never interprets it. The runtime
/// accepts a request only for a `Running` run owned by the caller's app
/// instance while its bounded FIFO input queue has capacity. Accepting the
/// request assigns the next per-run [`RunInputSequence`] in submission order
/// and returns a [`RunSteerReceipt`]. The queued input is delivered
/// cooperatively at a safe boundary without preempting Lua execution or an
/// in-flight host call.
///
/// A request for an unknown or foreign run, a run that is `Cancelling` or in
/// a terminal [`RunState`], a queue at capacity, or an input outside the
/// runtime value limits is rejected with
/// [`RuntimeErrorCode::RunInputRejected`].
#[derive(Clone, Debug, PartialEq)]
pub struct RunSteerRequest {
    run_id: RunId,
    input: HostValue,
}

impl RunSteerRequest {
    /// Creates a steer request for one run and its plugin-defined input.
    pub fn new(run_id: RunId, input: HostValue) -> Self {
        Self { run_id, input }
    }

    /// Returns the target run identity.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Returns the bounded input value.
    pub fn input(&self) -> &HostValue {
        &self.input
    }

    /// Consumes the request and returns its input value.
    pub fn into_input(self) -> HostValue {
        self.input
    }
}

/// Receipt for one steer input accepted into a run's bounded input queue.
///
/// A receipt proves acceptance and ordering only. It does not mean the Lua
/// plugin has observed or acted on the input, because delivery is cooperative
/// at a safe boundary chosen by the run. The assigned [`RunInputSequence`] is
/// strictly increasing per run in acceptance order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunSteerReceipt {
    protocol_version: RunProtocolVersion,
    run_id: RunId,
    sequence: RunInputSequence,
}

impl RunSteerReceipt {
    /// Creates a version 1 receipt for one accepted input.
    pub fn new(run_id: RunId, sequence: RunInputSequence) -> Self {
        Self {
            protocol_version: RunProtocolVersion::CURRENT,
            run_id,
            sequence,
        }
    }

    /// Returns the protocol version carried by the receipt.
    pub const fn protocol_version(&self) -> RunProtocolVersion {
        self.protocol_version
    }

    /// Returns the target run identity.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Returns the assigned per-run input sequence.
    pub const fn sequence(&self) -> RunInputSequence {
        self.sequence
    }
}

/// One steer input dequeued from a run's bounded input queue.
///
/// The runtime returns a `RunInput` only from an active `Running` run whose
/// owning app instance (and, for a context-addressed dequeue, plugin) matches
/// the caller's identity. It carries the per-run [`RunInputSequence`] assigned
/// when the runtime accepted the steer request, so the consumer can observe
/// submission order and deduplicate across cooperative delivery boundaries.
/// The payload is bounded [`HostValue`] data whose meaning belongs to the Lua
/// plugin that owns the run.
#[derive(Clone, Debug, PartialEq)]
pub struct RunInput {
    run_id: RunId,
    sequence: RunInputSequence,
    input: HostValue,
}

impl RunInput {
    pub(crate) fn new(run_id: RunId, sequence: RunInputSequence, input: HostValue) -> Self {
        Self {
            run_id,
            sequence,
            input,
        }
    }

    /// Returns the run identity the input was queued for.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Returns the per-run input sequence assigned at acceptance.
    pub const fn sequence(&self) -> RunInputSequence {
        self.sequence
    }

    /// Returns the bounded input value.
    pub fn input(&self) -> &HostValue {
        &self.input
    }

    /// Consumes the dequeued input and returns its value.
    pub fn into_input(self) -> HostValue {
        self.input
    }
}

/// A bounded transient output chunk on a named run stream.
///
/// For plugin-emitted chunks the stream label and payload semantics belong to
/// the producing Lua plugin; the runtime transports them without assigning
/// chat or agent meaning. Runtime model streaming is the other producer and
/// uses the closed [`ModelStreamLabel`](crate::ModelStreamLabel) vocabulary
/// for its bounded transient chunks. The payload uses the bounded
/// [`HostValue`] model, and the runtime applies value limits when data crosses
/// the Lua boundary and when it publishes the event. A chunk is transient
/// stream data and never a durable EventLog fact.
#[derive(Clone, Debug, PartialEq)]
pub struct RunStreamChunk {
    stream: String,
    payload: HostValue,
}

impl RunStreamChunk {
    /// Maximum UTF-8 byte length of a stream label.
    pub const MAX_STREAM_LABEL_BYTES: usize = 64;

    /// Creates an output chunk for one named stream.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `stream` is empty or
    /// longer than [`RunStreamChunk::MAX_STREAM_LABEL_BYTES`] UTF-8 bytes.
    pub fn new(stream: impl Into<String>, payload: HostValue) -> Result<Self, RuntimeError> {
        let stream = stream.into();
        validate_label("run stream label", &stream, Self::MAX_STREAM_LABEL_BYTES)?;
        Ok(Self { stream, payload })
    }

    /// Returns the producer-defined stream label.
    pub fn stream(&self) -> &str {
        &self.stream
    }

    /// Returns the bounded payload chunk.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the chunk and returns its payload.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }
}

/// A bounded transient progress update for one tool call.
///
/// `tool` identifies the producer's tool name and `payload` is bounded
/// [`HostValue`] progress data whose meaning belongs to the plugin; the
/// runtime never assigns agent-specific tool phases. The runtime applies value
/// limits to the payload at the Lua boundary and at publication. Tool
/// progress is transient stream data, not a durable EventLog fact.
#[derive(Clone, Debug, PartialEq)]
pub struct RunToolProgress {
    tool: String,
    payload: HostValue,
}

impl RunToolProgress {
    /// Maximum UTF-8 byte length of a tool name.
    pub const MAX_TOOL_NAME_BYTES: usize = 256;

    /// Creates a tool progress update for one tool.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `tool` is empty or
    /// longer than [`RunToolProgress::MAX_TOOL_NAME_BYTES`] UTF-8 bytes.
    pub fn new(tool: impl Into<String>, payload: HostValue) -> Result<Self, RuntimeError> {
        let tool = tool.into();
        validate_label("run tool name", &tool, Self::MAX_TOOL_NAME_BYTES)?;
        Ok(Self { tool, payload })
    }

    /// Returns the tool name.
    pub fn tool(&self) -> &str {
        &self.tool
    }

    /// Returns the bounded progress payload.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the update and returns its payload.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }
}

/// The generic category and payload of one transient run event.
///
/// Kinds cover runtime lifecycle states, named output stream chunks and tool
/// progress only. They stay free of chat or agent message schemas; complete
/// messages, tool calls and results, workflow transitions and run status
/// changes are recorded by the durable `eventlog/v1` runtime service instead.
#[derive(Clone, Debug, PartialEq)]
pub enum RunEventKind {
    /// The run entered a new generic lifecycle state.
    State(RunState),
    /// A bounded output chunk was published on a named transient stream.
    StreamChunk(RunStreamChunk),
    /// A bounded tool progress update was published.
    ToolProgress(RunToolProgress),
}

impl RunEventKind {
    /// Returns the stable lowercase kind spelling.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::State(_) => "state",
            Self::StreamChunk(_) => "stream_chunk",
            Self::ToolProgress(_) => "tool_progress",
        }
    }
}

impl fmt::Display for RunEventKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One transient event on the live event stream of a run.
///
/// An event carries its protocol version, owning run and app instance
/// identities, per-run [`RunEventSequence`] and generic [`RunEventKind`]. The
/// runtime assigns `sequence` in publication order starting at
/// [`RunEventSequence::FIRST`]; subscribers order and deduplicate by
/// `(run_id, sequence)` within one run and treat gaps as dropped transient
/// updates, because events are live stream data rather than a replayable log.
/// Token deltas and output chunks are never durable EventLog facts.
#[derive(Clone, Debug, PartialEq)]
pub struct RunEvent {
    protocol_version: RunProtocolVersion,
    run_id: RunId,
    instance_id: AppInstanceId,
    sequence: RunEventSequence,
    kind: RunEventKind,
}

impl RunEvent {
    /// Creates a version 1 run event for one published sequence.
    pub fn new(
        run_id: RunId,
        instance_id: AppInstanceId,
        sequence: RunEventSequence,
        kind: RunEventKind,
    ) -> Self {
        Self {
            protocol_version: RunProtocolVersion::CURRENT,
            run_id,
            instance_id,
            sequence,
            kind,
        }
    }

    /// Returns the protocol version carried by the event.
    pub const fn protocol_version(&self) -> RunProtocolVersion {
        self.protocol_version
    }

    /// Returns the run identity the event belongs to.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Returns the app instance identity that owns the run.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the per-run publication sequence.
    pub const fn sequence(&self) -> RunEventSequence {
        self.sequence
    }

    /// Returns the generic event kind and bounded payload.
    pub fn kind(&self) -> &RunEventKind {
        &self.kind
    }
}

fn validate_label(kind: &str, value: &str, max_bytes: usize) -> Result<(), RuntimeError> {
    if value.is_empty() || value.len() > max_bytes {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} must be 1 to {max_bytes} UTF-8 bytes"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use freya_kernel::KernelName;

    use super::*;

    fn test_run(sequence: u64) -> RunId {
        RunId::from_name(KernelName::from_string(format!("freya.run.{sequence}")))
    }

    fn test_instance(sequence: u64) -> AppInstanceId {
        AppInstanceId::from_name(KernelName::from_string(format!(
            "freya.instance.{sequence}"
        )))
    }

    fn expect_chunk(result: Result<RunStreamChunk, RuntimeError>, label: &str) -> RunStreamChunk {
        match result {
            Ok(chunk) => chunk,
            Err(error) => panic!("{label}: {error}"),
        }
    }

    fn expect_progress(
        result: Result<RunToolProgress, RuntimeError>,
        label: &str,
    ) -> RunToolProgress {
        match result {
            Ok(progress) => progress,
            Err(error) => panic!("{label}: {error}"),
        }
    }

    #[test]
    fn protocol_version_uses_the_stable_run_v1_spelling() {
        assert_eq!(RunProtocolVersion::V1.as_str(), "run/v1");
        assert_eq!(RunProtocolVersion::CURRENT, RunProtocolVersion::V1);
        assert_eq!(RunProtocolVersion::CURRENT.to_string(), "run/v1");
    }

    #[test]
    fn run_states_map_to_stable_lowercase_spellings_and_terminal_states() {
        let states = [
            (RunState::Running, "running", false),
            (RunState::Cancelling, "cancelling", false),
            (RunState::Completed, "completed", true),
            (RunState::Failed, "failed", true),
            (RunState::Cancelled, "cancelled", true),
        ];
        for (state, spelling, terminal) in states {
            assert_eq!(state.as_str(), spelling);
            assert_eq!(state.to_string(), spelling);
            assert_eq!(state.is_terminal(), terminal);
        }
    }

    #[test]
    fn run_event_kinds_have_stable_spellings() {
        let state = RunEventKind::State(RunState::Running);
        let chunk = RunEventKind::StreamChunk(expect_chunk(
            RunStreamChunk::new("output", HostValue::String("delta".to_owned())),
            "a valid stream chunk must be accepted",
        ));
        let progress = RunEventKind::ToolProgress(expect_progress(
            RunToolProgress::new("search", HostValue::String("indexing".to_owned())),
            "a valid tool progress update must be accepted",
        ));
        let kinds = [
            (state, "state"),
            (chunk, "stream_chunk"),
            (progress, "tool_progress"),
        ];
        for (kind, spelling) in kinds {
            assert_eq!(kind.as_str(), spelling);
            assert_eq!(kind.to_string(), spelling);
        }
    }

    #[test]
    fn run_sequences_reject_zero_and_step_strictly_per_run() {
        assert_eq!(RunInputSequence::FIRST.get(), 1);
        assert_eq!(RunEventSequence::FIRST.get(), 1);
        assert!(RunInputSequence::new(0).is_none());
        assert!(RunEventSequence::new(0).is_none());

        let input_first = RunInputSequence::FIRST;
        let input_second = match RunInputSequence::new(2) {
            Some(sequence) => sequence,
            None => panic!("sequence two must be valid"),
        };
        assert!(input_first < input_second);
        assert_eq!(input_first.next(), Some(input_second));
        let input_last = match RunInputSequence::new(u64::MAX) {
            Some(sequence) => sequence,
            None => panic!("the maximum sequence must be valid"),
        };
        assert_eq!(input_last.next(), None);

        let event_first = RunEventSequence::FIRST;
        let event_second = match RunEventSequence::new(2) {
            Some(sequence) => sequence,
            None => panic!("sequence two must be valid"),
        };
        assert!(event_first < event_second);
        assert_eq!(event_first.next(), Some(event_second));
        let event_last = match RunEventSequence::new(u64::MAX) {
            Some(sequence) => sequence,
            None => panic!("the maximum sequence must be valid"),
        };
        assert_eq!(event_last.next(), None);
    }

    #[test]
    fn steer_request_and_receipt_carry_identity_input_and_sequence() {
        let run = test_run(7);
        let input = HostValue::String("focus on tests".to_owned());
        let request = RunSteerRequest::new(run.clone(), input.clone());
        assert_eq!(request.run_id(), &run);
        assert_eq!(request.input(), &input);
        assert_eq!(request.clone(), request);
        assert_eq!(request.into_input(), input);

        let receipt = RunSteerReceipt::new(run.clone(), RunInputSequence::FIRST);
        assert_eq!(receipt.protocol_version(), RunProtocolVersion::V1);
        assert_eq!(receipt.run_id(), &run);
        assert_eq!(receipt.sequence(), RunInputSequence::FIRST);
        assert_eq!(
            receipt,
            RunSteerReceipt::new(run.clone(), RunInputSequence::FIRST)
        );

        let dequeued = RunInput::new(run.clone(), RunInputSequence::FIRST, input.clone());
        assert_eq!(dequeued.run_id(), &run);
        assert_eq!(dequeued.sequence(), RunInputSequence::FIRST);
        assert_eq!(dequeued.input(), &input);
        assert_eq!(dequeued.clone(), dequeued);
        assert_eq!(dequeued.into_input(), input);
    }

    #[test]
    fn run_events_carry_routing_identity_sequence_kind_and_version() {
        let run = test_run(3);
        let instance = test_instance(9);
        let chunk = expect_chunk(
            RunStreamChunk::new("answer", HostValue::String("hel".to_owned())),
            "a valid stream chunk must be accepted",
        );
        let first = RunEvent::new(
            run.clone(),
            instance.clone(),
            RunEventSequence::FIRST,
            RunEventKind::StreamChunk(chunk),
        );
        assert_eq!(first.protocol_version(), RunProtocolVersion::CURRENT);
        assert_eq!(first.run_id(), &run);
        assert_eq!(first.instance_id(), &instance);
        assert_eq!(first.sequence(), RunEventSequence::FIRST);
        assert_eq!(first.kind().as_str(), "stream_chunk");
        assert_eq!(first.clone(), first);

        let next_sequence = match RunEventSequence::FIRST.next() {
            Some(sequence) => sequence,
            None => panic!("sequence two must be valid"),
        };
        let second = RunEvent::new(
            run,
            instance,
            next_sequence,
            RunEventKind::State(RunState::Completed),
        );
        assert!(second.sequence() > first.sequence());
        assert_eq!(second.kind(), &RunEventKind::State(RunState::Completed));
        assert_ne!(first, second);
    }

    #[test]
    fn run_stream_chunks_and_tool_progress_validate_bounded_labels() {
        let payload = HostValue::Integer(1);
        let stream_label = "a".repeat(RunStreamChunk::MAX_STREAM_LABEL_BYTES);
        let chunk = expect_chunk(
            RunStreamChunk::new(stream_label, payload.clone()),
            "a stream label at the bound must be accepted",
        );
        assert_eq!(chunk.stream().len(), RunStreamChunk::MAX_STREAM_LABEL_BYTES);
        assert_eq!(chunk.payload(), &payload);
        assert_eq!(chunk.clone().into_payload(), payload);
        for invalid in [
            String::new(),
            "a".repeat(RunStreamChunk::MAX_STREAM_LABEL_BYTES + 1),
        ] {
            let error = match RunStreamChunk::new(invalid, HostValue::Null) {
                Ok(chunk) => panic!("expected an invalid stream label, got {chunk:?}"),
                Err(error) => error,
            };
            assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
        }

        let tool_label = "b".repeat(RunToolProgress::MAX_TOOL_NAME_BYTES);
        let progress = expect_progress(
            RunToolProgress::new(tool_label, payload.clone()),
            "a tool name at the bound must be accepted",
        );
        assert_eq!(progress.tool().len(), RunToolProgress::MAX_TOOL_NAME_BYTES);
        assert_eq!(progress.payload(), &payload);
        assert_eq!(progress.clone().into_payload(), payload);
        for invalid in [
            String::new(),
            "b".repeat(RunToolProgress::MAX_TOOL_NAME_BYTES + 1),
        ] {
            let error = match RunToolProgress::new(invalid, HostValue::Null) {
                Ok(progress) => panic!("expected an invalid tool name, got {progress:?}"),
                Err(error) => error,
            };
            assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
        }
    }
}
