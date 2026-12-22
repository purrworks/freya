//! Semantic event log envelope and closed core vocabulary (`eventlog/v1`).

use std::fmt;

use freya_lua_host::{HostValue, ValueLimits};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::{AppInstanceId, RunId};
use crate::run_protocol::RunState;

use super::identity::{
    validate_label, EventSequence, EventStreamId, LogEventId, MAX_INSTANCE_ID_BYTES,
    MAX_RUN_ID_BYTES,
};
use super::protocol::EventLogVersion;

/// Maximum UTF-8 byte length of a tool call identity.
const MAX_CALL_ID_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a tool name.
const MAX_TOOL_NAME_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a workflow state label.
const MAX_STATE_LABEL_BYTES: usize = 256;

/// One immutable durable semantic fact in an app instance event stream.
///
/// An entry carries the `eventlog/v1` schema version, its opaque
/// [`LogEventId`], the owning [`AppInstanceId`] and [`EventStreamId`], its
/// per-stream [`EventSequence`] and one closed core [`EventLogKind`]. The
/// runtime assigns identity and sequence in append order; a stream's first
/// sequence is [`EventSequence::FIRST`] and sequences strictly increase within
/// that stream only.
///
/// Entries are owned data. They never carry a runtime context, Lua state, UI
/// handle or transient stream update. A complete message, tool call, tool
/// result, user input, workflow transition or run status change may be an
/// entry; token deltas, output stream chunks and tool progress are not.
#[derive(Clone, Debug, PartialEq)]
pub struct EventLogEntry {
    version: EventLogVersion,
    event_id: LogEventId,
    instance_id: AppInstanceId,
    stream_id: EventStreamId,
    sequence: EventSequence,
    kind: EventLogKind,
}

impl EventLogEntry {
    /// Creates a version 1 entry for one durable semantic fact.
    pub fn new(
        event_id: LogEventId,
        instance_id: AppInstanceId,
        stream_id: EventStreamId,
        sequence: EventSequence,
        kind: EventLogKind,
    ) -> Self {
        Self {
            version: EventLogVersion::CURRENT,
            event_id,
            instance_id,
            stream_id,
            sequence,
            kind,
        }
    }

    /// Returns the event log schema version carried by the entry.
    pub const fn version(&self) -> EventLogVersion {
        self.version
    }

    /// Returns the stable identity of this entry.
    pub const fn event_id(&self) -> LogEventId {
        self.event_id
    }

    /// Returns the app instance that owns the event stream.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the stream the entry belongs to.
    pub fn stream_id(&self) -> &EventStreamId {
        &self.stream_id
    }

    /// Returns the per-stream ordering sequence of the entry.
    pub const fn sequence(&self) -> EventSequence {
        self.sequence
    }

    /// Returns the semantic kind and bounded payload.
    pub fn kind(&self) -> &EventLogKind {
        &self.kind
    }

    /// Returns the fieldless tag of the semantic kind.
    pub fn kind_tag(&self) -> EventLogKindTag {
        self.kind.tag()
    }

    /// Returns the compact reference to this entry used by projection updates.
    pub fn reference(&self) -> EventLogRef {
        EventLogRef::new(
            self.event_id,
            self.instance_id.clone(),
            self.stream_id.clone(),
            self.sequence,
            self.kind.tag(),
        )
    }
}

/// Compact reference to one durable event log entry.
///
/// A reference carries the entry identity, owning app instance, stream,
/// per-stream sequence and semantic kind tag, but no payload. Projection
/// updates use it to name the durable fact that produced a delta while keeping
/// sequence ordering and kind visible to subscribers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventLogRef {
    event_id: LogEventId,
    instance_id: AppInstanceId,
    stream_id: EventStreamId,
    sequence: EventSequence,
    kind: EventLogKindTag,
}

impl EventLogRef {
    /// Creates a reference to one durable semantic fact.
    pub fn new(
        event_id: LogEventId,
        instance_id: AppInstanceId,
        stream_id: EventStreamId,
        sequence: EventSequence,
        kind: EventLogKindTag,
    ) -> Self {
        Self {
            event_id,
            instance_id,
            stream_id,
            sequence,
            kind,
        }
    }

    /// Returns the referenced entry identity.
    pub const fn event_id(&self) -> LogEventId {
        self.event_id
    }

    /// Returns the app instance that owns the referenced entry.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the stream the referenced entry belongs to.
    pub fn stream_id(&self) -> &EventStreamId {
        &self.stream_id
    }

    /// Returns the per-stream sequence of the referenced entry.
    pub const fn sequence(&self) -> EventSequence {
        self.sequence
    }

    /// Returns the fieldless semantic kind tag of the referenced entry.
    pub const fn kind(&self) -> EventLogKindTag {
        self.kind
    }
}

/// Closed core semantic event vocabulary for `eventlog/v1`.
///
/// The vocabulary names generic semantic facts only: complete messages, tool
/// calls, tool results, user or steer inputs, workflow transitions and run
/// status changes. App-defined shape lives in the bounded
/// [`HostValue`] payload of a kind and belongs to the owning app or plugin
/// schema; the runtime never interprets it.
///
/// The vocabulary is closed for `eventlog/v1`: there is no token delta,
/// output stream chunk, tool progress or live [`RunEvent`](crate::RunEvent)
/// variant, because those are transient stream data rather than durable facts.
/// Adding a new core semantic fact requires a documented new event log schema
/// version; apps cannot invent arbitrary kind names.
#[derive(Clone, Debug, PartialEq)]
pub enum EventLogKind {
    /// A complete message fact; the bounded payload carries the app-defined
    /// message schema, never token-by-token deltas.
    Message(MessageEvent),
    /// A tool call fact with generic call identity, tool name and bounded
    /// arguments.
    ToolCall(ToolCallEvent),
    /// A tool result fact correlated by call identity with a bounded payload.
    ToolResult(ToolResultEvent),
    /// A complete user or steer input fact with a bounded app-defined payload.
    UserInput(UserInputEvent),
    /// A workflow state transition between two bounded state labels.
    WorkflowTransition(WorkflowTransitionEvent),
    /// A generic run status change using the `run/v1` run identity and state.
    RunStatusChange(RunStatusChangeEvent),
}

impl EventLogKind {
    /// Returns the stable lowercase kind spelling.
    pub fn as_str(&self) -> &'static str {
        self.tag().as_str()
    }

    /// Returns the fieldless kind tag used by references and projection
    /// updates.
    pub fn tag(&self) -> EventLogKindTag {
        match self {
            Self::Message(_) => EventLogKindTag::Message,
            Self::ToolCall(_) => EventLogKindTag::ToolCall,
            Self::ToolResult(_) => EventLogKindTag::ToolResult,
            Self::UserInput(_) => EventLogKindTag::UserInput,
            Self::WorkflowTransition(_) => EventLogKindTag::WorkflowTransition,
            Self::RunStatusChange(_) => EventLogKindTag::RunStatusChange,
        }
    }
}

impl fmt::Display for EventLogKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Fieldless tag of one closed core semantic event kind.
///
/// Tags are carried by [`EventLogRef`] and projection updates so subscribers
/// can see which core fact produced an update without copying its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventLogKindTag {
    /// A complete message fact, spelled `message`.
    Message,
    /// A tool call fact, spelled `tool_call`.
    ToolCall,
    /// A tool result fact, spelled `tool_result`.
    ToolResult,
    /// A complete user or steer input fact, spelled `user_input`.
    UserInput,
    /// A workflow state transition fact, spelled `workflow_transition`.
    WorkflowTransition,
    /// A run status change fact, spelled `run_status_change`.
    RunStatusChange,
}

impl EventLogKindTag {
    /// Returns the stable lowercase kind spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::UserInput => "user_input",
            Self::WorkflowTransition => "workflow_transition",
            Self::RunStatusChange => "run_status_change",
        }
    }
}

impl fmt::Display for EventLogKindTag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A complete message fact.
///
/// The bounded payload carries the app-defined message shape, for example a
/// chat app's role and content fields or another app's notification record.
/// The runtime never interprets it. Token deltas and partial stream chunks are
/// not messages and are never durable log entries.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageEvent {
    payload: HostValue,
}

impl MessageEvent {
    /// Creates a complete message fact from its bounded app-defined payload.
    pub fn new(payload: HostValue) -> Self {
        Self { payload }
    }

    /// Returns the bounded app-defined message payload.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the fact and returns its bounded payload.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }
}

/// A tool call fact.
///
/// `call_id` and `tool` are generic, bounded runtime-visible labels that let a
/// later [`ToolResultEvent`] correlate with the call and let projections index
/// tool activity. `arguments` is bounded [`HostValue`] data whose schema
/// belongs to the tool definition or app.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallEvent {
    call_id: String,
    tool: String,
    arguments: HostValue,
}

impl ToolCallEvent {
    /// Maximum UTF-8 byte length of a tool call identity.
    pub const MAX_CALL_ID_BYTES: usize = MAX_CALL_ID_BYTES;

    /// Maximum UTF-8 byte length of a tool name.
    pub const MAX_TOOL_NAME_BYTES: usize = MAX_TOOL_NAME_BYTES;

    /// Creates a tool call fact from validated call identity, tool name and
    /// bounded arguments.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`](crate::RuntimeErrorCode::InvalidArgument)
    /// when `call_id` or `tool` is empty or longer than its byte bound.
    pub fn new(
        call_id: impl Into<String>,
        tool: impl Into<String>,
        arguments: HostValue,
    ) -> Result<Self, RuntimeError> {
        let call_id = call_id.into();
        let tool = tool.into();
        validate_label("tool call id", &call_id, Self::MAX_CALL_ID_BYTES)?;
        validate_label("tool name", &tool, Self::MAX_TOOL_NAME_BYTES)?;
        Ok(Self {
            call_id,
            tool,
            arguments,
        })
    }

    /// Returns the bounded tool call identity used to correlate its result.
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// Returns the bounded tool name.
    pub fn tool(&self) -> &str {
        &self.tool
    }

    /// Returns the bounded tool arguments.
    pub fn arguments(&self) -> &HostValue {
        &self.arguments
    }

    /// Consumes the fact and returns its bounded arguments.
    pub fn into_arguments(self) -> HostValue {
        self.arguments
    }
}

/// A tool result fact correlated with one tool call.
///
/// `call_id` matches the originating [`ToolCallEvent`] and `payload` is
/// bounded [`HostValue`] data whose result or error schema belongs to the tool
/// definition or app. The runtime never interprets the result payload.
/// Incremental tool progress updates remain transient run events, not durable
/// results.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolResultEvent {
    call_id: String,
    payload: HostValue,
}

impl ToolResultEvent {
    /// Maximum UTF-8 byte length of a tool call identity.
    pub const MAX_CALL_ID_BYTES: usize = MAX_CALL_ID_BYTES;

    /// Creates a tool result fact for one validated call identity.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`](crate::RuntimeErrorCode::InvalidArgument)
    /// when `call_id` is empty or longer than
    /// [`ToolResultEvent::MAX_CALL_ID_BYTES`] UTF-8 bytes.
    pub fn new(call_id: impl Into<String>, payload: HostValue) -> Result<Self, RuntimeError> {
        let call_id = call_id.into();
        validate_label("tool call id", &call_id, Self::MAX_CALL_ID_BYTES)?;
        Ok(Self { call_id, payload })
    }

    /// Returns the bounded tool call identity this result belongs to.
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// Returns the bounded app-defined result payload.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the fact and returns its bounded result payload.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }
}

/// A complete user or steer input fact.
///
/// The bounded payload carries the app- or plugin-defined input shape, such as
/// submitted text, attachments or a steer request's input value. The runtime
/// never interprets it. Live delivery acceptance is not itself a durable fact;
/// only the recorded complete input is an entry, and token deltas are never
/// entries.
#[derive(Clone, Debug, PartialEq)]
pub struct UserInputEvent {
    payload: HostValue,
}

impl UserInputEvent {
    /// Creates a complete user or steer input fact from its bounded payload.
    pub fn new(payload: HostValue) -> Self {
        Self { payload }
    }

    /// Returns the bounded app-defined input payload.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the fact and returns its bounded payload.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }
}

/// A workflow state transition fact.
///
/// `from` and `to` are bounded workflow state labels owned by the app or
/// plugin; `payload` is bounded [`HostValue`] transition detail whose schema
/// also belongs to the app. The runtime does not assign workflow phases.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowTransitionEvent {
    from: String,
    to: String,
    payload: HostValue,
}

impl WorkflowTransitionEvent {
    /// Maximum UTF-8 byte length of one workflow state label.
    pub const MAX_STATE_LABEL_BYTES: usize = MAX_STATE_LABEL_BYTES;

    /// Creates a workflow transition fact between two validated state labels.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`](crate::RuntimeErrorCode::InvalidArgument)
    /// when `from` or `to` is empty or longer than
    /// [`WorkflowTransitionEvent::MAX_STATE_LABEL_BYTES`] UTF-8 bytes.
    pub fn new(
        from: impl Into<String>,
        to: impl Into<String>,
        payload: HostValue,
    ) -> Result<Self, RuntimeError> {
        let from = from.into();
        let to = to.into();
        validate_label("workflow source state", &from, Self::MAX_STATE_LABEL_BYTES)?;
        validate_label("workflow target state", &to, Self::MAX_STATE_LABEL_BYTES)?;
        Ok(Self { from, to, payload })
    }

    /// Returns the bounded source workflow state label.
    pub fn from(&self) -> &str {
        &self.from
    }

    /// Returns the bounded target workflow state label.
    pub fn to(&self) -> &str {
        &self.to
    }

    /// Returns the bounded app-defined transition detail.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the fact and returns its bounded transition detail.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }
}

/// A generic run status change fact.
///
/// It records that one run entered a `run/v1` [`RunState`]. Planning phases,
/// tool-selection policy and approval decisions never appear here; those
/// belong to apps or plugins and their own payloads or projection schemas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunStatusChangeEvent {
    run_id: RunId,
    state: RunState,
}

impl RunStatusChangeEvent {
    /// Creates a run status change fact.
    pub fn new(run_id: RunId, state: RunState) -> Self {
        Self { run_id, state }
    }

    /// Returns the run that changed status.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Returns the generic run state the run entered.
    pub const fn state(&self) -> RunState {
        self.state
    }
}

/// Validates one durable entry against the `eventlog/v1` schema and payload
/// limits.
///
/// The event log service and the file codec use this fail-closed check so a
/// stored or newly appended entry can never carry an unsupported schema
/// version, an invalid label, a non-finite number or a payload beyond the
/// configured [`ValueLimits`].
pub(super) fn validate_entry(
    entry: &EventLogEntry,
    limits: &ValueLimits,
) -> Result<(), RuntimeError> {
    if entry.version != EventLogVersion::CURRENT {
        return Err(RuntimeError::new(
            RuntimeErrorCode::EventLogUnsupported,
            format!(
                "unsupported event log schema version `{}`; expected `{}`",
                entry.version,
                EventLogVersion::CURRENT
            ),
        ));
    }
    validate_log_label(
        "app instance id",
        entry.instance_id.as_str(),
        MAX_INSTANCE_ID_BYTES,
    )?;
    validate_log_label(
        "event stream id",
        entry.stream_id.as_str(),
        EventStreamId::MAX_BYTES,
    )?;
    validate_kind(&entry.kind, limits)
}

/// Validates one semantic kind and its bounded payload against `limits`.
pub(super) fn validate_kind(kind: &EventLogKind, limits: &ValueLimits) -> Result<(), RuntimeError> {
    match kind {
        EventLogKind::Message(event) => validate_payload("message payload", &event.payload, limits),
        EventLogKind::ToolCall(event) => {
            validate_log_label(
                "tool call id",
                &event.call_id,
                ToolCallEvent::MAX_CALL_ID_BYTES,
            )?;
            validate_log_label("tool name", &event.tool, ToolCallEvent::MAX_TOOL_NAME_BYTES)?;
            validate_payload("tool call arguments", &event.arguments, limits)
        }
        EventLogKind::ToolResult(event) => {
            validate_log_label(
                "tool call id",
                &event.call_id,
                ToolResultEvent::MAX_CALL_ID_BYTES,
            )?;
            validate_payload("tool result payload", &event.payload, limits)
        }
        EventLogKind::UserInput(event) => {
            validate_payload("user input payload", &event.payload, limits)
        }
        EventLogKind::WorkflowTransition(event) => {
            validate_log_label(
                "workflow source state",
                &event.from,
                WorkflowTransitionEvent::MAX_STATE_LABEL_BYTES,
            )?;
            validate_log_label(
                "workflow target state",
                &event.to,
                WorkflowTransitionEvent::MAX_STATE_LABEL_BYTES,
            )?;
            validate_payload("workflow transition payload", &event.payload, limits)
        }
        EventLogKind::RunStatusChange(event) => {
            validate_log_label("run id", event.run_id.as_str(), MAX_RUN_ID_BYTES)
        }
    }
}

fn validate_log_label(kind: &str, value: &str, max_bytes: usize) -> Result<(), RuntimeError> {
    validate_label(kind, value, max_bytes).map_err(|error| event_log_invalid(error.message()))
}

pub(super) fn validate_payload(
    label: &str,
    value: &HostValue,
    limits: &ValueLimits,
) -> Result<(), RuntimeError> {
    let mut budget = PayloadBudget::default();
    validate_payload_at(label, value, limits, 0, &mut budget)
}

#[derive(Default)]
struct PayloadBudget {
    values: usize,
    string_bytes: usize,
}

impl PayloadBudget {
    fn charge_value(&mut self, label: &str, limits: &ValueLimits) -> Result<(), RuntimeError> {
        self.values = self.values.saturating_add(1);
        if self.values > limits.max_total_values {
            return Err(event_log_invalid(format!(
                "{label} exceeds {} total values",
                limits.max_total_values
            )));
        }
        Ok(())
    }

    fn charge_string(
        &mut self,
        label: &str,
        text: &str,
        limits: &ValueLimits,
    ) -> Result<(), RuntimeError> {
        validate_payload_string(label, text, limits)?;
        self.string_bytes = self.string_bytes.saturating_add(text.len());
        if self.string_bytes > limits.max_total_string_bytes {
            return Err(event_log_invalid(format!(
                "{label} exceeds {} total string bytes",
                limits.max_total_string_bytes
            )));
        }
        Ok(())
    }
}

fn validate_payload_at(
    label: &str,
    value: &HostValue,
    limits: &ValueLimits,
    depth: usize,
    budget: &mut PayloadBudget,
) -> Result<(), RuntimeError> {
    budget.charge_value(label, limits)?;
    match value {
        HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => Ok(()),
        HostValue::Float(number) => {
            if number.is_finite() {
                Ok(())
            } else {
                Err(event_log_invalid(format!(
                    "{label} contains a non-finite number"
                )))
            }
        }
        HostValue::String(text) => budget.charge_string(label, text, limits),
        HostValue::Array(items) => {
            if depth >= limits.max_depth {
                return Err(event_log_invalid(format!(
                    "{label} nesting exceeds {} levels",
                    limits.max_depth
                )));
            }
            if items.len() > limits.max_items {
                return Err(event_log_invalid(format!(
                    "{label} exceeds {} entries",
                    limits.max_items
                )));
            }
            for item in items {
                validate_payload_at(label, item, limits, depth + 1, budget)?;
            }
            Ok(())
        }
        HostValue::Map(entries) => {
            if depth >= limits.max_depth {
                return Err(event_log_invalid(format!(
                    "{label} nesting exceeds {} levels",
                    limits.max_depth
                )));
            }
            if entries.len() > limits.max_items {
                return Err(event_log_invalid(format!(
                    "{label} exceeds {} entries",
                    limits.max_items
                )));
            }
            for (key, item) in entries {
                budget.charge_value(label, limits)?;
                budget.charge_string(label, key, limits)?;
                validate_payload_at(label, item, limits, depth + 1, budget)?;
            }
            Ok(())
        }
    }
}

fn validate_payload_string(
    label: &str,
    text: &str,
    limits: &ValueLimits,
) -> Result<(), RuntimeError> {
    if text.len() > limits.max_string_bytes {
        return Err(event_log_invalid(format!(
            "{label} contains a string longer than {} UTF-8 bytes",
            limits.max_string_bytes
        )));
    }
    Ok(())
}

fn event_log_invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::EventLogInvalid, message)
}
