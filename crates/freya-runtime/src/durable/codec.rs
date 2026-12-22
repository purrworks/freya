//! Closed JSON record codec for the durable `eventlog/v1` log.
//!
//! Serialization lives at this adapter boundary rather than in the event log
//! service: [`EventLogCodec`] is the seam between an owned [`EventLogEntry`]
//! and one encoded record, and [`EventLogJsonCodec`] implements the closed
//! single-line `eventlog/v1` JSON record format using `serde_json`.
//!
//! A record is one JSON object with the fields `version`, `event_id`,
//! `instance_id`, `stream_id`, `sequence`, `kind` and the kind-specific bounded
//! payload fields described by [`EventLogKind`]. Decoding is fail-closed:
//! malformed JSON, duplicate or unknown object fields, missing fields, wrong
//! value types, zero event identities or sequences, unsupported schema
//! versions, unknown or transient kinds such as token deltas, labels beyond
//! their bounds and payloads outside the configured
//! [`ValueLimits`] are rejected with [`RuntimeErrorCode::EventLogInvalid`] or
//! [`RuntimeErrorCode::EventLogUnsupported`]. Encoding revalidates the entry
//! and caps the encoded record size.

use std::collections::BTreeSet;

use freya_kernel::KernelName;
use freya_lua_host::{HostValue, ValueLimits};
use serde_json::{Map, Value};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::{AppInstanceId, RunId};
use crate::run_protocol::RunState;

use super::event::{
    validate_entry, EventLogEntry, EventLogKind, MessageEvent, RunStatusChangeEvent, ToolCallEvent,
    ToolResultEvent, UserInputEvent, WorkflowTransitionEvent,
};
use super::identity::{
    EventSequence, EventStreamId, LogEventId, MAX_INSTANCE_ID_BYTES, MAX_RUN_ID_BYTES,
};
use super::protocol::EventLogVersion;

/// Maximum UTF-8 byte length of one encoded event log record accepted or
/// produced by [`EventLogJsonCodec`].
const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;

/// Extra JSON container levels around one bounded payload: the root record
/// object plus a payload field container and room for the record envelope.
const RECORD_ENVELOPE_DEPTH: usize = 4;

/// Upper bound on JSON container nesting accepted by the duplicate-key
/// scanner, matching `serde_json`'s own default recursion limit so a deep line
/// is rejected as [`RuntimeErrorCode::EventLogInvalid`] before either scanner
/// or parser can exhaust the Rust stack.
const MAX_SCAN_NESTING_DEPTH: usize = 128;

/// Returns the container nesting limit for the duplicate-key scanner.
///
/// The scanner must accept every record whose payload can satisfy the codec's
/// [`ValueLimits::max_depth`], plus the root record and payload envelope, while
/// remaining bounded independently of the input line length.
fn scan_nesting_limit(limits: &ValueLimits) -> usize {
    limits
        .max_depth
        .saturating_add(RECORD_ENVELOPE_DEPTH)
        .min(MAX_SCAN_NESTING_DEPTH)
}

/// Codec seam between one durable event log entry and its encoded record.
///
/// A codec owns only serialization and deserialization of `eventlog/v1` data.
/// It performs no filesystem I/O, executes no Lua or provider code, never
/// talks to the Host Capability Broker and never grants authority. Storage
/// implementations compose a codec with a durable backend.
pub trait EventLogCodec {
    /// Encodes one validated entry as a bounded single-line record.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::EventLogInvalid`] when the entry violates
    /// `eventlog/v1` payload, label or representation bounds and
    /// [`RuntimeErrorCode::EventLogUnsupported`] for an unsupported schema
    /// version.
    fn encode(&self, entry: &EventLogEntry) -> Result<String, RuntimeError>;

    /// Decodes and validates one encoded record into an owned entry.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::EventLogInvalid`] for malformed JSON,
    /// duplicate, missing or unknown fields, wrong value types, zero event
    /// identities or sequences, invalid labels, unknown or transient kinds and
    /// payloads beyond the codec value limits, and
    /// [`RuntimeErrorCode::EventLogUnsupported`] for an unsupported schema
    /// version.
    fn decode(&self, encoded: &str) -> Result<EventLogEntry, RuntimeError>;
}

/// Closed single-line JSON codec for `eventlog/v1` records.
///
/// The encoded record is one JSON object with exactly these fields:
///
/// - `version`: required string, currently `eventlog/v1`;
/// - `event_id`: required non-zero unsigned integer;
/// - `instance_id`: required bounded app instance identity string;
/// - `stream_id`: required bounded event stream identity string;
/// - `sequence`: required non-zero unsigned integer;
/// - `kind`: required closed semantic kind string;
/// - kind-specific fields: `payload` for `message`, `user_input` and
///   `tool_result` (the last also requires `call_id`), `call_id` and `tool`
///   with `arguments` for `tool_call`, `from` and `to` with `payload` for
///   `workflow_transition`, and `run_id` with `state` for `run_status_change`.
///
/// No other fields are accepted. Payloads are converted to and from the
/// bounded [`HostValue`] model using the codec's [`ValueLimits`]; non-finite
/// floats have no encoded representation and are rejected rather than
/// silently replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventLogJsonCodec {
    value_limits: ValueLimits,
}

impl EventLogJsonCodec {
    /// Maximum UTF-8 byte length of one encoded record accepted or produced by
    /// this codec.
    pub const MAX_RECORD_BYTES: usize = MAX_RECORD_BYTES;

    /// Creates a JSON event log codec using the default [`ValueLimits`].
    pub fn new() -> Self {
        Self {
            value_limits: ValueLimits::default(),
        }
    }

    /// Creates a JSON event log codec with explicit payload limits.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when any limit is zero.
    pub fn with_value_limits(value_limits: ValueLimits) -> Result<Self, RuntimeError> {
        value_limits.validate().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        Ok(Self { value_limits })
    }

    /// Returns the payload limits enforced by this codec.
    pub fn value_limits(&self) -> &ValueLimits {
        &self.value_limits
    }
}

impl Default for EventLogJsonCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLogCodec for EventLogJsonCodec {
    fn encode(&self, entry: &EventLogEntry) -> Result<String, RuntimeError> {
        validate_entry(entry, &self.value_limits)?;
        let encoded = serde_json::to_string(&encode_entry(entry))
            .map_err(|error| invalid(format!("cannot encode event log record: {error}")))?;
        if encoded.len() > Self::MAX_RECORD_BYTES {
            return Err(invalid(format!(
                "encoded event log record exceeds the {} byte limit",
                Self::MAX_RECORD_BYTES
            )));
        }
        Ok(encoded)
    }

    fn decode(&self, encoded: &str) -> Result<EventLogEntry, RuntimeError> {
        if encoded.len() > Self::MAX_RECORD_BYTES {
            return Err(invalid(format!(
                "event log record exceeds the {} byte limit",
                Self::MAX_RECORD_BYTES
            )));
        }
        let scan_limit = scan_nesting_limit(&self.value_limits);
        let duplicate = match find_duplicate_object_key(encoded, scan_limit) {
            Ok(duplicate) => duplicate,
            Err(JsonScanError::TooDeep) => {
                return Err(invalid(format!(
                    "event log record JSON nesting exceeds {scan_limit} levels"
                )))
            }
            Err(JsonScanError::Malformed) => None,
        };
        if let Some(duplicate) = duplicate {
            return Err(invalid(format!(
                "event log record has duplicate field `{duplicate}`"
            )));
        }
        let value: Value = serde_json::from_str(encoded)
            .map_err(|error| invalid(format!("event log record is not valid JSON: {error}")))?;
        let mut root = into_object(value, "event log record")?;
        let version = take_string(&mut root, "version", "")?;
        if version != EventLogVersion::CURRENT.as_str() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::EventLogUnsupported,
                format!(
                    "unsupported event log schema version `{version}`; expected `{}`",
                    EventLogVersion::CURRENT
                ),
            ));
        }
        let event_id_value = take_u64(&mut root, "event_id", "")?;
        let event_id = LogEventId::new(event_id_value)
            .ok_or_else(|| invalid("field `event_id` must be non-zero"))?;
        let instance_text = take_string(&mut root, "instance_id", "")?;
        validate_decoded_label("app instance id", &instance_text, MAX_INSTANCE_ID_BYTES)?;
        let instance_id = AppInstanceId::from_name(KernelName::from_string(instance_text));
        let stream_text = take_string(&mut root, "stream_id", "")?;
        let stream_id =
            EventStreamId::new(stream_text).map_err(|error| invalid(error.message()))?;
        let sequence_value = take_u64(&mut root, "sequence", "")?;
        let sequence = EventSequence::new(sequence_value)
            .ok_or_else(|| invalid("field `sequence` must be non-zero"))?;
        let kind_text = take_string(&mut root, "kind", "")?;
        let kind = decode_kind(&mut root, &kind_text, &self.value_limits)?;
        if let Some(extra) = root.keys().next() {
            return Err(invalid(format!(
                "event log record has unknown field `{extra}`"
            )));
        }
        let entry = EventLogEntry::new(event_id, instance_id, stream_id, sequence, kind);
        validate_entry(&entry, &self.value_limits)?;
        Ok(entry)
    }
}

fn encode_entry(entry: &EventLogEntry) -> Value {
    let mut object = Map::new();
    let _previous = object.insert(
        "version".to_owned(),
        Value::String(entry.version().as_str().to_owned()),
    );
    let _previous = object.insert(
        "event_id".to_owned(),
        Value::Number(entry.event_id().value().into()),
    );
    let _previous = object.insert(
        "instance_id".to_owned(),
        Value::String(entry.instance_id().as_str().to_owned()),
    );
    let _previous = object.insert(
        "stream_id".to_owned(),
        Value::String(entry.stream_id().as_str().to_owned()),
    );
    let _previous = object.insert(
        "sequence".to_owned(),
        Value::Number(entry.sequence().get().into()),
    );
    let _previous = object.insert(
        "kind".to_owned(),
        Value::String(entry.kind().as_str().to_owned()),
    );
    match entry.kind() {
        EventLogKind::Message(event) => {
            let _previous = object.insert("payload".to_owned(), encode_host_value(event.payload()));
        }
        EventLogKind::ToolCall(event) => {
            let _previous = object.insert(
                "call_id".to_owned(),
                Value::String(event.call_id().to_owned()),
            );
            let _previous =
                object.insert("tool".to_owned(), Value::String(event.tool().to_owned()));
            let _previous =
                object.insert("arguments".to_owned(), encode_host_value(event.arguments()));
        }
        EventLogKind::ToolResult(event) => {
            let _previous = object.insert(
                "call_id".to_owned(),
                Value::String(event.call_id().to_owned()),
            );
            let _previous = object.insert("payload".to_owned(), encode_host_value(event.payload()));
        }
        EventLogKind::UserInput(event) => {
            let _previous = object.insert("payload".to_owned(), encode_host_value(event.payload()));
        }
        EventLogKind::WorkflowTransition(event) => {
            let _previous =
                object.insert("from".to_owned(), Value::String(event.from().to_owned()));
            let _previous = object.insert("to".to_owned(), Value::String(event.to().to_owned()));
            let _previous = object.insert("payload".to_owned(), encode_host_value(event.payload()));
        }
        EventLogKind::RunStatusChange(event) => {
            let _previous = object.insert(
                "run_id".to_owned(),
                Value::String(event.run_id().as_str().to_owned()),
            );
            let _previous = object.insert(
                "state".to_owned(),
                Value::String(event.state().as_str().to_owned()),
            );
        }
    }
    Value::Object(object)
}

fn encode_host_value(value: &HostValue) -> Value {
    value.to_json()
}

fn decode_kind(
    root: &mut Map<String, Value>,
    kind: &str,
    limits: &ValueLimits,
) -> Result<EventLogKind, RuntimeError> {
    match kind {
        "message" => {
            let payload = decode_payload(root, "payload", limits)?;
            Ok(EventLogKind::Message(MessageEvent::new(payload)))
        }
        "tool_call" => {
            let call_id = take_string(root, "call_id", "")?;
            let tool = take_string(root, "tool", "")?;
            let arguments = decode_payload(root, "arguments", limits)?;
            let event = ToolCallEvent::new(call_id, tool, arguments).map_err(|error| {
                invalid(format!("tool call event is invalid: {}", error.message()))
            })?;
            Ok(EventLogKind::ToolCall(event))
        }
        "tool_result" => {
            let call_id = take_string(root, "call_id", "")?;
            let payload = decode_payload(root, "payload", limits)?;
            let event = ToolResultEvent::new(call_id, payload).map_err(|error| {
                invalid(format!("tool result event is invalid: {}", error.message()))
            })?;
            Ok(EventLogKind::ToolResult(event))
        }
        "user_input" => {
            let payload = decode_payload(root, "payload", limits)?;
            Ok(EventLogKind::UserInput(UserInputEvent::new(payload)))
        }
        "workflow_transition" => {
            let from = take_string(root, "from", "")?;
            let to = take_string(root, "to", "")?;
            let payload = decode_payload(root, "payload", limits)?;
            let event = WorkflowTransitionEvent::new(from, to, payload).map_err(|error| {
                invalid(format!(
                    "workflow transition event is invalid: {}",
                    error.message()
                ))
            })?;
            Ok(EventLogKind::WorkflowTransition(event))
        }
        "run_status_change" => {
            let run_text = take_string(root, "run_id", "")?;
            validate_decoded_label("run id", &run_text, MAX_RUN_ID_BYTES)?;
            let run_id = RunId::from_name(KernelName::from_string(run_text));
            let state_text = take_string(root, "state", "")?;
            let state = decode_run_state(&state_text)?;
            Ok(EventLogKind::RunStatusChange(RunStatusChangeEvent::new(
                run_id, state,
            )))
        }
        unknown => Err(invalid(format!(
            "unknown event log kind `{unknown}`; eventlog/v1 has a closed semantic vocabulary"
        ))),
    }
}

fn decode_payload(
    root: &mut Map<String, Value>,
    key: &str,
    limits: &ValueLimits,
) -> Result<HostValue, RuntimeError> {
    let value = take_value(root, key, "")?;
    HostValue::from_json(&value, limits).map_err(|error| {
        invalid(format!(
            "field `{key}` is not a valid bounded host value: {error}"
        ))
    })
}

fn decode_run_state(state: &str) -> Result<RunState, RuntimeError> {
    match state {
        "running" => Ok(RunState::Running),
        "cancelling" => Ok(RunState::Cancelling),
        "completed" => Ok(RunState::Completed),
        "failed" => Ok(RunState::Failed),
        "cancelled" => Ok(RunState::Cancelled),
        unknown => Err(invalid(format!(
            "unknown run state `{unknown}` in run status change event"
        ))),
    }
}

fn validate_decoded_label(kind: &str, value: &str, max_bytes: usize) -> Result<(), RuntimeError> {
    super::identity::validate_label(kind, value, max_bytes)
        .map_err(|error| invalid(error.message()))
}

fn into_object(value: Value, path: &str) -> Result<Map<String, Value>, RuntimeError> {
    match value {
        Value::Object(object) => Ok(object),
        other => Err(invalid(format!(
            "`{path}` must be an object, found {}",
            value_kind(&other)
        ))),
    }
}

fn take_value(
    object: &mut Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Value, RuntimeError> {
    object
        .remove(key)
        .ok_or_else(|| invalid(format!("field `{}` is required", field_label(path, key))))
}

fn take_string(
    object: &mut Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<String, RuntimeError> {
    let label = field_label(path, key);
    match take_value(object, key, path)? {
        Value::String(value) => Ok(value),
        other => Err(invalid(format!(
            "field `{label}` must be a string, found {}",
            value_kind(&other)
        ))),
    }
}

fn take_u64(object: &mut Map<String, Value>, key: &str, path: &str) -> Result<u64, RuntimeError> {
    let label = field_label(path, key);
    match take_value(object, key, path)? {
        Value::Number(number) => number.as_u64().ok_or_else(|| {
            invalid(format!(
                "field `{label}` must be a non-negative integer, found {number}"
            ))
        }),
        other => Err(invalid(format!(
            "field `{label}` must be a non-negative integer, found {}",
            value_kind(&other)
        ))),
    }
}

fn field_label(path: &str, field: &str) -> String {
    if path.is_empty() {
        field.to_owned()
    } else {
        format!("{path}.{field}")
    }
}

enum JsonScanError {
    Malformed,
    TooDeep,
}

fn find_duplicate_object_key(
    source: &str,
    max_nesting: usize,
) -> Result<Option<String>, JsonScanError> {
    let bytes = source.as_bytes();
    let mut index = 0usize;
    let mut duplicate = None;
    scan_json_value(bytes, source, &mut index, &mut duplicate, 0, max_nesting)?;
    Ok(duplicate)
}

fn scan_json_value(
    bytes: &[u8],
    source: &str,
    index: &mut usize,
    duplicate: &mut Option<String>,
    depth: usize,
    max_nesting: usize,
) -> Result<(), JsonScanError> {
    skip_json_whitespace(bytes, index);
    match bytes.get(*index).copied().ok_or(JsonScanError::Malformed)? {
        b'{' => {
            if depth >= max_nesting {
                return Err(JsonScanError::TooDeep);
            }
            *index += 1;
            skip_json_whitespace(bytes, index);
            if bytes.get(*index) == Some(&b'}') {
                *index += 1;
                return Ok(());
            }
            let mut seen = BTreeSet::new();
            loop {
                skip_json_whitespace(bytes, index);
                let key = scan_json_string(bytes, source, index)?;
                if !seen.insert(key.clone()) && duplicate.is_none() {
                    *duplicate = Some(key);
                }
                skip_json_whitespace(bytes, index);
                if bytes.get(*index) != Some(&b':') {
                    return Err(JsonScanError::Malformed);
                }
                *index += 1;
                scan_json_value(bytes, source, index, duplicate, depth + 1, max_nesting)?;
                skip_json_whitespace(bytes, index);
                match bytes.get(*index) {
                    Some(b',') => *index += 1,
                    Some(b'}') => {
                        *index += 1;
                        return Ok(());
                    }
                    _ => return Err(JsonScanError::Malformed),
                }
            }
        }
        b'[' => {
            if depth >= max_nesting {
                return Err(JsonScanError::TooDeep);
            }
            *index += 1;
            skip_json_whitespace(bytes, index);
            if bytes.get(*index) == Some(&b']') {
                *index += 1;
                return Ok(());
            }
            loop {
                scan_json_value(bytes, source, index, duplicate, depth + 1, max_nesting)?;
                skip_json_whitespace(bytes, index);
                match bytes.get(*index) {
                    Some(b',') => *index += 1,
                    Some(b']') => {
                        *index += 1;
                        return Ok(());
                    }
                    _ => return Err(JsonScanError::Malformed),
                }
            }
        }
        b'"' => {
            let _ = scan_json_string(bytes, source, index)?;
            Ok(())
        }
        _ => {
            let start = *index;
            while let Some(&byte) = bytes.get(*index) {
                if matches!(byte, b',' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                *index += 1;
            }
            if *index == start {
                return Err(JsonScanError::Malformed);
            }
            Ok(())
        }
    }
}

fn scan_json_string(
    bytes: &[u8],
    source: &str,
    index: &mut usize,
) -> Result<String, JsonScanError> {
    if bytes.get(*index) != Some(&b'"') {
        return Err(JsonScanError::Malformed);
    }
    let start = *index;
    *index += 1;
    while let Some(&byte) = bytes.get(*index) {
        *index += 1;
        if byte == b'\\' {
            if *index >= bytes.len() {
                return Err(JsonScanError::Malformed);
            }
            *index += 1;
        } else if byte == b'"' {
            let token = source.get(start..*index).ok_or(JsonScanError::Malformed)?;
            return serde_json::from_str::<String>(token).map_err(|_| JsonScanError::Malformed);
        }
    }
    Err(JsonScanError::Malformed)
}

fn skip_json_whitespace(bytes: &[u8], index: &mut usize) {
    while let Some(&byte) = bytes.get(*index) {
        if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
            *index += 1;
        } else {
            break;
        }
    }
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::EventLogInvalid, message)
}
