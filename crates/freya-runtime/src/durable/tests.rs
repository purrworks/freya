//! Unit tests for the `eventlog/v1` and `projection/v1` schema contracts.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, MutexGuard};
use std::thread;

use freya_kernel::KernelName;

use crate::durable::{
    EventLogCodec, EventLogEntry, EventLogJsonCodec, EventLogKind, EventLogKindTag, EventLogLimits,
    EventLogRef, EventLogService, EventLogStore, EventLogVersion, EventSequence, EventStreamId,
    FileEventLogStore, LogEventId, MemoryEventLogStore, MessageEvent, ProjectionCheckpoint,
    ProjectionCursor, ProjectionId, ProjectionReconnectOutcome, ProjectionReconnectRequest,
    ProjectionRevision, ProjectionSnapshot, ProjectionUpdate, ProjectionUpdateOrder,
    ProjectionVersion, RunStatusChangeEvent, ToolCallEvent, ToolResultEvent, UserInputEvent,
    WorkflowTransitionEvent,
};
use crate::error::RuntimeErrorCode;
use crate::identity::{AppInstanceId, RunId};
use crate::run_protocol::RunState;
use crate::{HostValue, RuntimeError, ValueLimits};

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_code<T>(result: Result<T, RuntimeError>, code: RuntimeErrorCode, context: &str) {
    let error = match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    };
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(
        !error.message().is_empty(),
        "{context}: error message must not be empty"
    );
}

fn stream(value: &str) -> EventStreamId {
    expect_ok(EventStreamId::new(value), "valid event stream id")
}

fn projection(value: &str) -> ProjectionId {
    expect_ok(ProjectionId::new(value), "valid projection id")
}

fn event_id(value: u64) -> LogEventId {
    match LogEventId::new(value) {
        Some(id) => id,
        None => panic!("event id must be non-zero"),
    }
}

fn sequence(value: u64) -> EventSequence {
    match EventSequence::new(value) {
        Some(sequence) => sequence,
        None => panic!("sequence must be non-zero"),
    }
}

fn instance(sequence: u64) -> AppInstanceId {
    AppInstanceId::from_name(KernelName::from_string(format!(
        "freya.instance.{sequence}"
    )))
}

fn run(sequence: u64) -> RunId {
    RunId::from_name(KernelName::from_string(format!("freya.run.{sequence}")))
}

fn sample_message() -> EventLogKind {
    EventLogKind::Message(MessageEvent::new(HostValue::String(
        "complete message".to_owned(),
    )))
}

fn sample_tool_call() -> EventLogKind {
    EventLogKind::ToolCall(expect_ok(
        ToolCallEvent::new("call-1", "search", HostValue::Null),
        "valid tool call",
    ))
}

fn sample_tool_result() -> EventLogKind {
    EventLogKind::ToolResult(expect_ok(
        ToolResultEvent::new("call-1", HostValue::Null),
        "valid tool result",
    ))
}

fn sample_user_input() -> EventLogKind {
    EventLogKind::UserInput(UserInputEvent::new(HostValue::String(
        "focus on tests".to_owned(),
    )))
}

fn sample_workflow_transition() -> EventLogKind {
    EventLogKind::WorkflowTransition(expect_ok(
        WorkflowTransitionEvent::new("planning", "executing", HostValue::Null),
        "valid workflow transition",
    ))
}

fn sample_run_status() -> EventLogKind {
    EventLogKind::RunStatusChange(RunStatusChangeEvent::new(run(7), RunState::Completed))
}

fn sample_kinds() -> [EventLogKind; 6] {
    [
        sample_message(),
        sample_tool_call(),
        sample_tool_result(),
        sample_user_input(),
        sample_workflow_transition(),
        sample_run_status(),
    ]
}

fn tag_arm(kind: &EventLogKind) -> EventLogKindTag {
    match kind {
        EventLogKind::Message(_) => EventLogKindTag::Message,
        EventLogKind::ToolCall(_) => EventLogKindTag::ToolCall,
        EventLogKind::ToolResult(_) => EventLogKindTag::ToolResult,
        EventLogKind::UserInput(_) => EventLogKindTag::UserInput,
        EventLogKind::WorkflowTransition(_) => EventLogKindTag::WorkflowTransition,
        EventLogKind::RunStatusChange(_) => EventLogKindTag::RunStatusChange,
    }
}

fn tag_spelling(tag: EventLogKindTag) -> &'static str {
    match tag {
        EventLogKindTag::Message => "message",
        EventLogKindTag::ToolCall => "tool_call",
        EventLogKindTag::ToolResult => "tool_result",
        EventLogKindTag::UserInput => "user_input",
        EventLogKindTag::WorkflowTransition => "workflow_transition",
        EventLogKindTag::RunStatusChange => "run_status_change",
    }
}

#[test]
fn event_log_and_projection_versions_use_stable_v1_spellings() {
    assert_eq!(EventLogVersion::V1.as_str(), "eventlog/v1");
    assert_eq!(EventLogVersion::CURRENT, EventLogVersion::V1);
    assert_eq!(EventLogVersion::CURRENT.to_string(), "eventlog/v1");

    assert_eq!(ProjectionVersion::V1.as_str(), "projection/v1");
    assert_eq!(ProjectionVersion::CURRENT, ProjectionVersion::V1);
    assert_eq!(ProjectionVersion::CURRENT.to_string(), "projection/v1");
    assert_ne!(
        EventLogVersion::CURRENT.as_str(),
        ProjectionVersion::CURRENT.as_str()
    );
}

#[test]
fn event_ordering_newtypes_reject_zero_and_stop_at_overflow() {
    assert_eq!(EventSequence::FIRST.get(), 1);
    assert_eq!(EventSequence::FIRST.to_string(), "1");
    assert!(EventSequence::new(0).is_none());
    let second = sequence(2);
    assert!(EventSequence::FIRST < second);
    assert_eq!(EventSequence::FIRST.next(), Some(second));
    assert_eq!(sequence(u64::MAX).next(), None);

    assert!(LogEventId::new(0).is_none());
    let id = event_id(12);
    assert_eq!(id.value(), 12);
    assert_eq!(id.to_string(), "log-event:12");
    assert!(event_id(1) < id);

    assert_eq!(ProjectionRevision::INITIAL.value(), 0);
    assert_eq!(ProjectionRevision::INITIAL.to_string(), "0");
    let next_revision = match ProjectionRevision::INITIAL.next() {
        Some(revision) => revision,
        None => panic!("initial revision must have a successor"),
    };
    assert_eq!(next_revision, ProjectionRevision::new(1));
    assert_eq!(next_revision.value(), 1);
    assert_eq!(ProjectionRevision::new(u64::MAX).next(), None);
}

#[test]
fn stream_and_projection_ids_validate_bounded_labels() {
    let max_stream = "s".repeat(EventStreamId::MAX_BYTES);
    let stream_id = stream(&max_stream);
    assert_eq!(stream_id.as_str(), max_stream);
    assert_eq!(stream_id.to_string(), max_stream);
    for invalid in [String::new(), "s".repeat(EventStreamId::MAX_BYTES + 1)] {
        expect_code(
            EventStreamId::new(invalid),
            RuntimeErrorCode::InvalidArgument,
            "invalid event stream id",
        );
    }

    let max_projection = "p".repeat(ProjectionId::MAX_BYTES);
    let projection_id = projection(&max_projection);
    assert_eq!(projection_id.as_str(), max_projection);
    assert_eq!(projection_id.to_string(), max_projection);
    for invalid in [String::new(), "p".repeat(ProjectionId::MAX_BYTES + 1)] {
        expect_code(
            ProjectionId::new(invalid),
            RuntimeErrorCode::InvalidArgument,
            "invalid projection id",
        );
    }
}

#[test]
fn semantic_event_kinds_have_stable_spellings_and_cover_core_facts() {
    let kinds = sample_kinds();
    let expected = [
        "message",
        "tool_call",
        "tool_result",
        "user_input",
        "workflow_transition",
        "run_status_change",
    ];
    for (kind, spelling) in kinds.iter().zip(expected) {
        let tag = tag_arm(kind);
        assert_eq!(kind.tag(), tag);
        assert_eq!(kind.as_str(), spelling);
        assert_eq!(kind.to_string(), spelling);
        assert_eq!(tag.as_str(), spelling);
        assert_eq!(tag.to_string(), spelling);
        assert_eq!(tag_spelling(tag), spelling);
    }
}

#[test]
fn transient_deltas_and_live_run_chunks_are_not_semantic_event_kinds() {
    let kinds = sample_kinds();
    let spellings: Vec<&str> = kinds.iter().map(EventLogKind::as_str).collect();
    assert_eq!(
        spellings,
        vec![
            "message",
            "tool_call",
            "tool_result",
            "user_input",
            "workflow_transition",
            "run_status_change",
        ]
    );
    let transient = [
        "delta",
        "token_delta",
        "stream_chunk",
        "tool_progress",
        "state",
        "run_event",
    ];
    for spelling in transient {
        assert!(
            !spellings.contains(&spelling),
            "transient update `{spelling}` must not be a semantic event kind"
        );
    }
}

#[test]
fn event_log_entry_carries_identity_stream_sequence_kind_and_reference() {
    let instance_id = instance(4);
    let stream_id = stream("conversation:alpha");
    let kind = sample_message();
    let entry = EventLogEntry::new(
        event_id(1),
        instance_id.clone(),
        stream_id.clone(),
        EventSequence::FIRST,
        kind.clone(),
    );
    assert_eq!(entry.version(), EventLogVersion::V1);
    assert_eq!(entry.event_id(), event_id(1));
    assert_eq!(entry.instance_id(), &instance_id);
    assert_eq!(entry.stream_id(), &stream_id);
    assert_eq!(entry.sequence(), EventSequence::FIRST);
    assert_eq!(entry.kind(), &kind);
    assert_eq!(entry.kind_tag(), EventLogKindTag::Message);
    assert_eq!(entry.clone(), entry);

    let reference = entry.reference();
    let expected_reference = EventLogRef::new(
        event_id(1),
        instance_id.clone(),
        stream_id.clone(),
        EventSequence::FIRST,
        EventLogKindTag::Message,
    );
    assert_eq!(reference, expected_reference);
    assert_eq!(reference.event_id(), event_id(1));
    assert_eq!(reference.instance_id(), &instance_id);
    assert_eq!(reference.stream_id(), &stream_id);
    assert_eq!(reference.sequence(), EventSequence::FIRST);
    assert_eq!(reference.kind(), EventLogKindTag::Message);

    let next = EventLogEntry::new(
        event_id(2),
        instance_id.clone(),
        stream_id.clone(),
        sequence(2),
        kind.clone(),
    );
    assert!(next.sequence() > entry.sequence());
    let other_stream = EventLogEntry::new(
        event_id(3),
        instance_id,
        stream("workflow:beta"),
        EventSequence::FIRST,
        kind,
    );
    assert_ne!(other_stream.stream_id(), entry.stream_id());
    assert_eq!(other_stream.sequence(), entry.sequence());
}

#[test]
fn tool_events_validate_call_identity_and_preserve_bounded_payloads() {
    let call_id = "c".repeat(ToolCallEvent::MAX_CALL_ID_BYTES);
    let tool_name = "t".repeat(ToolCallEvent::MAX_TOOL_NAME_BYTES);
    let arguments = HostValue::String("query".to_owned());
    let call = expect_ok(
        ToolCallEvent::new(call_id.clone(), tool_name.clone(), arguments.clone()),
        "tool call at label bounds",
    );
    assert_eq!(call.call_id(), call_id);
    assert_eq!(call.tool(), tool_name);
    assert_eq!(call.arguments(), &arguments);
    assert_eq!(call.clone().into_arguments(), arguments);

    for (invalid_call_id, valid_tool) in [
        (String::new(), "search".to_owned()),
        (
            "c".repeat(ToolCallEvent::MAX_CALL_ID_BYTES + 1),
            "search".to_owned(),
        ),
    ] {
        expect_code(
            ToolCallEvent::new(invalid_call_id, valid_tool, HostValue::Null),
            RuntimeErrorCode::InvalidArgument,
            "invalid tool call id",
        );
    }
    for (valid_call_id, invalid_tool) in [
        ("call-1".to_owned(), String::new()),
        (
            "call-1".to_owned(),
            "t".repeat(ToolCallEvent::MAX_TOOL_NAME_BYTES + 1),
        ),
    ] {
        expect_code(
            ToolCallEvent::new(valid_call_id, invalid_tool, HostValue::Null),
            RuntimeErrorCode::InvalidArgument,
            "invalid tool name",
        );
    }

    let result_payload = HostValue::String("ok".to_owned());
    let result = expect_ok(
        ToolResultEvent::new(&call_id, result_payload.clone()),
        "tool result at call id bound",
    );
    assert_eq!(result.call_id(), call_id);
    assert_eq!(result.payload(), &result_payload);
    assert_eq!(result.clone().into_payload(), result_payload);
    for invalid in [
        String::new(),
        "c".repeat(ToolResultEvent::MAX_CALL_ID_BYTES + 1),
    ] {
        expect_code(
            ToolResultEvent::new(invalid, HostValue::Null),
            RuntimeErrorCode::InvalidArgument,
            "invalid tool result call id",
        );
    }
}

#[test]
fn message_user_input_workflow_and_run_status_events_preserve_facts() {
    let message_payload = HostValue::String("done".to_owned());
    let message = MessageEvent::new(message_payload.clone());
    assert_eq!(message.payload(), &message_payload);
    assert_eq!(message.clone().into_payload(), message_payload);

    let input_payload = HostValue::String("steer".to_owned());
    let user_input = UserInputEvent::new(input_payload.clone());
    assert_eq!(user_input.payload(), &input_payload);
    assert_eq!(user_input.clone().into_payload(), input_payload);

    let max_state = "s".repeat(WorkflowTransitionEvent::MAX_STATE_LABEL_BYTES);
    let detail = HostValue::String("detail".to_owned());
    let transition = expect_ok(
        WorkflowTransitionEvent::new(max_state.clone(), "executing", detail.clone()),
        "workflow transition at state label bound",
    );
    assert_eq!(transition.from(), max_state);
    assert_eq!(transition.to(), "executing");
    assert_eq!(transition.payload(), &detail);
    assert_eq!(transition.clone().into_payload(), detail);
    for (invalid_from, invalid_to, context) in [
        (String::new(), "executing".to_owned(), "empty source state"),
        (
            "s".repeat(WorkflowTransitionEvent::MAX_STATE_LABEL_BYTES + 1),
            "executing".to_owned(),
            "oversized source state",
        ),
        ("planning".to_owned(), String::new(), "empty target state"),
        (
            "planning".to_owned(),
            "s".repeat(WorkflowTransitionEvent::MAX_STATE_LABEL_BYTES + 1),
            "oversized target state",
        ),
    ] {
        expect_code(
            WorkflowTransitionEvent::new(invalid_from, invalid_to, HostValue::Null),
            RuntimeErrorCode::InvalidArgument,
            context,
        );
    }

    let run_id = run(7);
    let status = RunStatusChangeEvent::new(run_id.clone(), RunState::Failed);
    assert_eq!(status.run_id(), &run_id);
    assert_eq!(status.state(), RunState::Failed);
    assert_eq!(status, RunStatusChangeEvent::new(run_id, RunState::Failed));
}

#[test]
fn projection_cursor_spelling_and_since_sequence_track_stream_position() {
    let stream_id = stream("chat/conversation-1");
    let start = ProjectionCursor::start(stream_id.clone());
    assert_eq!(start.stream_id(), &stream_id);
    assert_eq!(start.last_sequence(), None);
    assert_eq!(start.since_sequence(), Some(EventSequence::FIRST));
    assert_eq!(start.to_string(), "chat/conversation-1@start");

    let after_first = ProjectionCursor::after(stream_id.clone(), EventSequence::FIRST);
    assert_eq!(after_first.last_sequence(), Some(EventSequence::FIRST));
    assert_eq!(after_first.since_sequence(), Some(sequence(2)));
    assert_eq!(after_first.to_string(), "chat/conversation-1@1");

    let at_max = ProjectionCursor::after(stream_id, sequence(u64::MAX));
    assert_eq!(at_max.last_sequence(), Some(sequence(u64::MAX)));
    assert_eq!(at_max.since_sequence(), None);
    assert_eq!(
        at_max.to_string(),
        format!("chat/conversation-1@{}", u64::MAX)
    );
}

#[test]
fn projection_cursor_classifies_next_duplicate_stale_and_gap_updates() {
    let stream_id = stream("workflow:alpha");
    let start = ProjectionCursor::start(stream_id.clone());
    assert_eq!(
        start.classify(EventSequence::FIRST),
        ProjectionUpdateOrder::Next
    );
    assert_eq!(start.classify(sequence(2)), ProjectionUpdateOrder::Gap);

    let after_three = ProjectionCursor::after(stream_id.clone(), sequence(3));
    assert_eq!(
        after_three.classify(sequence(2)),
        ProjectionUpdateOrder::Stale
    );
    assert_eq!(
        after_three.classify(sequence(3)),
        ProjectionUpdateOrder::Duplicate
    );
    assert_eq!(
        after_three.classify(sequence(4)),
        ProjectionUpdateOrder::Next
    );
    assert_eq!(
        after_three.classify(sequence(5)),
        ProjectionUpdateOrder::Gap
    );

    let at_max = ProjectionCursor::after(stream_id, sequence(u64::MAX));
    assert_eq!(
        at_max.classify(sequence(u64::MAX)),
        ProjectionUpdateOrder::Duplicate
    );
    assert_eq!(
        at_max.classify(sequence(u64::MAX - 1)),
        ProjectionUpdateOrder::Stale
    );

    let spellings = [
        (ProjectionUpdateOrder::Next, "next"),
        (ProjectionUpdateOrder::Duplicate, "duplicate"),
        (ProjectionUpdateOrder::Stale, "stale"),
        (ProjectionUpdateOrder::Gap, "gap"),
    ];
    for (order, spelling) in spellings {
        assert_eq!(order.as_str(), spelling);
        assert_eq!(order.to_string(), spelling);
    }
}

#[test]
fn projection_cursors_compare_and_deduplicate_by_stream_and_sequence() {
    let alpha = stream("conversation:alpha");
    let beta = stream("conversation:beta");
    let start = ProjectionCursor::start(alpha.clone());
    let after_one = ProjectionCursor::after(alpha.clone(), EventSequence::FIRST);
    let after_two = ProjectionCursor::after(alpha.clone(), sequence(2));

    assert_eq!(start, ProjectionCursor::start(alpha.clone()));
    assert_ne!(start, after_one);
    assert!(start < after_one);
    assert!(after_one < after_two);
    assert_ne!(
        ProjectionCursor::after(alpha, EventSequence::FIRST),
        ProjectionCursor::after(beta, EventSequence::FIRST)
    );

    let mut cursors = BTreeSet::new();
    assert!(cursors.insert(start));
    assert!(!cursors.insert(ProjectionCursor::start(stream("conversation:alpha"))));
    assert!(cursors.insert(after_one));
    assert!(cursors.insert(after_two));
    assert_eq!(cursors.len(), 3);
}

#[test]
fn projection_checkpoint_and_snapshot_own_cursor_revision_and_state() {
    let projection_id = projection("chat.transcript");
    let instance_id = instance(3);
    let stream_id = stream("conversation:alpha");
    let cursor = ProjectionCursor::after(stream_id.clone(), sequence(2));
    let checkpoint = ProjectionCheckpoint::new(cursor.clone(), ProjectionRevision::new(4));
    assert_eq!(checkpoint.cursor(), &cursor);
    assert_eq!(checkpoint.stream_id(), &stream_id);
    assert_eq!(checkpoint.last_sequence(), Some(sequence(2)));
    assert_eq!(checkpoint.since_sequence(), Some(sequence(3)));
    assert_eq!(checkpoint.revision(), ProjectionRevision::new(4));
    assert_eq!(
        checkpoint,
        ProjectionCheckpoint::new(cursor, ProjectionRevision::new(4))
    );

    let state = HostValue::String("transcript".to_owned());
    let snapshot = ProjectionSnapshot::new(
        projection_id.clone(),
        instance_id.clone(),
        checkpoint.clone(),
        state.clone(),
    );
    assert_eq!(snapshot.version(), ProjectionVersion::V1);
    assert_eq!(snapshot.projection_id(), &projection_id);
    assert_eq!(snapshot.instance_id(), &instance_id);
    assert_eq!(snapshot.checkpoint(), &checkpoint);
    assert_eq!(snapshot.cursor(), checkpoint.cursor());
    assert_eq!(snapshot.revision(), ProjectionRevision::new(4));
    assert_eq!(snapshot.state(), &state);
    assert_eq!(snapshot.clone(), snapshot);
    assert_eq!(snapshot.clone().into_state(), state);

    let advanced = ProjectionSnapshot::new(
        projection_id,
        instance_id,
        ProjectionCheckpoint::new(
            ProjectionCursor::after(stream_id, sequence(3)),
            ProjectionRevision::new(5),
        ),
        HostValue::Null,
    );
    assert!(advanced.revision() > snapshot.revision());
    assert_ne!(advanced, snapshot);
}

#[test]
fn projection_update_carries_source_event_reference_sequence_kind_and_delta() {
    let projection_id = projection("chat.transcript");
    let instance_id = instance(2);
    let stream_id = stream("conversation:alpha");
    let entry = EventLogEntry::new(
        event_id(9),
        instance_id.clone(),
        stream_id.clone(),
        sequence(3),
        sample_message(),
    );
    let reference = entry.reference();
    let delta = HostValue::String("append".to_owned());
    let update = ProjectionUpdate::new(projection_id.clone(), reference.clone(), delta.clone());
    assert_eq!(update.version(), ProjectionVersion::V1);
    assert_eq!(update.projection_id(), &projection_id);
    assert_eq!(update.event(), &reference);
    assert_eq!(update.instance_id(), &instance_id);
    assert_eq!(update.stream_id(), &stream_id);
    assert_eq!(update.sequence(), sequence(3));
    assert_eq!(update.event_id(), event_id(9));
    assert_eq!(update.kind(), EventLogKindTag::Message);
    assert_eq!(update.delta(), &delta);
    assert_eq!(update.clone(), update);
    assert_eq!(update.into_delta(), delta);
}

#[test]
fn projection_reconnect_request_exposes_since_sequence_revision_and_outcomes() {
    let projection_id = projection("chat.transcript");
    let instance_id = instance(6);
    let stream_id = stream("conversation:alpha");
    let checkpoint = ProjectionCheckpoint::new(
        ProjectionCursor::after(stream_id.clone(), sequence(2)),
        ProjectionRevision::new(5),
    );
    let request = ProjectionReconnectRequest::new(
        projection_id.clone(),
        instance_id.clone(),
        checkpoint.clone(),
    );
    assert_eq!(request.version(), ProjectionVersion::V1);
    assert_eq!(request.projection_id(), &projection_id);
    assert_eq!(request.instance_id(), &instance_id);
    assert_eq!(request.checkpoint(), &checkpoint);
    assert_eq!(request.cursor(), checkpoint.cursor());
    assert_eq!(request.stream_id(), &stream_id);
    assert_eq!(request.since_sequence(), Some(sequence(3)));
    assert_eq!(request.revision(), ProjectionRevision::new(5));
    assert_eq!(
        request,
        ProjectionReconnectRequest::new(projection_id.clone(), instance_id.clone(), checkpoint)
    );

    let empty = ProjectionReconnectRequest::new(
        projection_id,
        instance_id,
        ProjectionCheckpoint::new(
            ProjectionCursor::start(stream_id),
            ProjectionRevision::INITIAL,
        ),
    );
    assert_eq!(empty.since_sequence(), Some(EventSequence::FIRST));
    assert_eq!(empty.revision(), ProjectionRevision::INITIAL);

    let outcomes = [
        (ProjectionReconnectOutcome::Resume, "resume"),
        (
            ProjectionReconnectOutcome::RebuildFromLog,
            "rebuild_from_log",
        ),
    ];
    for (outcome, spelling) in outcomes {
        assert_eq!(outcome.as_str(), spelling);
        assert_eq!(outcome.to_string(), spelling);
    }
    assert_ne!(
        ProjectionReconnectOutcome::Resume,
        ProjectionReconnectOutcome::RebuildFromLog
    );
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn expect_error<T>(result: Result<T, RuntimeError>, context: &str) -> RuntimeError {
    match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    }
}

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-eventlog-{label}-{}-{counter}",
            std::process::id()
        ));
        match fs::create_dir_all(&path) {
            Ok(()) => Self { path },
            Err(error) => panic!("cannot create temp root `{}`: {error}", path.display()),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ScriptedStore {
    entries: Mutex<Vec<EventLogEntry>>,
}

impl ScriptedStore {
    fn new(entries: Vec<EventLogEntry>) -> Self {
        Self {
            entries: Mutex::new(entries),
        }
    }
}

impl EventLogStore for ScriptedStore {
    fn load_entries(&self, _limit: usize) -> Result<Vec<EventLogEntry>, RuntimeError> {
        Ok(lock(&self.entries).clone())
    }

    fn append_entry(&self, entry: &EventLogEntry) -> Result<(), RuntimeError> {
        lock(&self.entries).push(entry.clone());
        Ok(())
    }
}

struct ToggleStore {
    entries: Mutex<Vec<EventLogEntry>>,
    fail_next: AtomicBool,
}

impl ToggleStore {
    fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            fail_next: AtomicBool::new(false),
        }
    }

    fn fail_next(&self) {
        self.fail_next.store(true, Ordering::Release);
    }
}

impl EventLogStore for ToggleStore {
    fn load_entries(&self, limit: usize) -> Result<Vec<EventLogEntry>, RuntimeError> {
        let entries = lock(&self.entries);
        if entries.len() > limit {
            return Err(RuntimeError::new(
                RuntimeErrorCode::EventLogFull,
                "toggle store load exceeds limit",
            ));
        }
        Ok(entries.clone())
    }

    fn append_entry(&self, entry: &EventLogEntry) -> Result<(), RuntimeError> {
        if self.fail_next.swap(false, Ordering::AcqRel) {
            return Err(RuntimeError::new(
                RuntimeErrorCode::EventLogUnavailable,
                "simulated event log append failure",
            ));
        }
        lock(&self.entries).push(entry.clone());
        Ok(())
    }
}

fn stored_entry(
    id_value: u64,
    instance_id: &AppInstanceId,
    stream_id: &EventStreamId,
    sequence_value: u64,
    kind: EventLogKind,
) -> EventLogEntry {
    EventLogEntry::new(
        event_id(id_value),
        instance_id.clone(),
        stream_id.clone(),
        sequence(sequence_value),
        kind,
    )
}

fn append_raw(path: &Path, text: &str) {
    let mut file = match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => file,
        Err(error) => panic!(
            "cannot open `{}` for raw test append: {error}",
            path.display()
        ),
    };
    if let Err(error) = file.write_all(text.as_bytes()) {
        panic!(
            "cannot append raw test bytes to `{}`: {error}",
            path.display()
        );
    }
}

fn default_limits() -> EventLogLimits {
    EventLogLimits::default()
}

#[test]
fn event_log_service_assigns_contiguous_sequences_and_monotonic_ids_across_streams() {
    let service = expect_ok(
        EventLogService::in_memory_with_limits(default_limits()),
        "service",
    );
    let first_instance = instance(1);
    let second_instance = instance(2);
    let alpha = stream("alpha");
    let beta = stream("beta");

    let first = expect_ok(
        service.append(&first_instance, &alpha, sample_message()),
        "first alpha append",
    );
    let second = expect_ok(
        service.append(&first_instance, &alpha, sample_tool_call()),
        "second alpha append",
    );
    let third = expect_ok(
        service.append(&first_instance, &beta, sample_user_input()),
        "first beta append",
    );
    let fourth = expect_ok(
        service.append(&second_instance, &alpha, sample_user_input()),
        "foreign instance append",
    );

    assert_eq!(first.sequence(), EventSequence::FIRST);
    assert_eq!(second.sequence(), sequence(2));
    assert_eq!(third.sequence(), EventSequence::FIRST);
    assert_eq!(fourth.sequence(), EventSequence::FIRST);
    assert_eq!(first.version(), EventLogVersion::V1);
    assert_eq!(first.instance_id(), &first_instance);
    assert_eq!(first.stream_id(), &alpha);
    assert_eq!(second.event_id().value(), 2);
    assert_eq!(third.event_id().value(), 3);
    assert_eq!(fourth.event_id().value(), 4);
    assert!(first.event_id() < second.event_id());
    assert!(second.event_id() < third.event_id());
    assert!(third.event_id() < fourth.event_id());

    let alpha_entries = expect_ok(
        service.read_events(&first_instance, &alpha, None, 16),
        "read alpha",
    );
    assert_eq!(alpha_entries, vec![first.clone(), second.clone()]);
    let page = expect_ok(
        service.read_events(&first_instance, &alpha, None, 1),
        "read first alpha page",
    );
    assert_eq!(page, vec![first.clone()]);
    let after_first = expect_ok(
        service.read_events(&first_instance, &alpha, Some(first.sequence()), 1),
        "read alpha after first",
    );
    assert_eq!(after_first, vec![second.clone()]);
    let after_latest = expect_ok(
        service.read_events(&first_instance, &alpha, Some(second.sequence()), 8),
        "read alpha after latest",
    );
    assert!(after_latest.is_empty());
    let missing = expect_ok(
        service.read_events(&first_instance, &stream("missing"), None, 8),
        "read missing stream",
    );
    assert!(missing.is_empty());
    expect_code(
        service.read_events(&first_instance, &alpha, None, 0),
        RuntimeErrorCode::InvalidArgument,
        "zero read limit",
    );
    expect_code(
        service.read_events(
            &first_instance,
            &alpha,
            None,
            EventLogLimits::DEFAULT_MAX_READ_ENTRIES + 1,
        ),
        RuntimeErrorCode::InvalidArgument,
        "unbounded read limit",
    );

    assert_eq!(
        service.latest_sequence(&first_instance, &alpha),
        Some(second.sequence())
    );
    assert_eq!(
        service.latest_sequence(&first_instance, &stream("missing")),
        None
    );
    let metadata = match service.stream_metadata(&first_instance, &alpha) {
        Some(metadata) => metadata,
        None => panic!("alpha metadata must exist"),
    };
    assert_eq!(metadata.instance_id(), &first_instance);
    assert_eq!(metadata.stream_id(), &alpha);
    assert_eq!(metadata.entry_count(), 2);
    assert_eq!(metadata.latest_sequence(), Some(second.sequence()));
    assert_eq!(metadata.latest_event_id(), Some(second.event_id()));
    assert!(service
        .stream_metadata(&first_instance, &stream("missing"))
        .is_none());

    let streams = service.list_streams(&first_instance);
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0].stream_id(), &alpha);
    assert_eq!(streams[1].stream_id(), &beta);
    assert_eq!(streams[0].entry_count(), 2);
    assert_eq!(streams[1].entry_count(), 1);
    assert_eq!(service.list_streams(&second_instance).len(), 1);
    assert!(service.list_streams(&instance(99)).is_empty());
    assert_eq!(third.sequence(), EventSequence::FIRST);
    assert_eq!(fourth.sequence(), EventSequence::FIRST);
}

#[test]
fn event_log_service_rejects_invalid_payloads_without_consuming_sequences() {
    let limits = expect_ok(
        EventLogLimits::new(ValueLimits::new(2, 2, 32), 8, 4, 8, 16),
        "small limits",
    );
    let service = expect_ok(EventLogService::in_memory_with_limits(limits), "service");
    let instance_id = instance(1);
    let stream_id = stream("alpha");
    let oversized_text = "x".repeat(33);

    let oversized =
        EventLogKind::Message(MessageEvent::new(HostValue::String(oversized_text.clone())));
    expect_code(
        service.append(&instance_id, &stream_id, oversized),
        RuntimeErrorCode::EventLogInvalid,
        "oversized payload string",
    );
    let non_finite = EventLogKind::Message(MessageEvent::new(HostValue::Float(f64::NAN)));
    expect_code(
        service.append(&instance_id, &stream_id, non_finite),
        RuntimeErrorCode::EventLogInvalid,
        "non-finite payload",
    );
    let too_many_items = EventLogKind::UserInput(UserInputEvent::new(HostValue::Array(vec![
        HostValue::Null,
        HostValue::Null,
        HostValue::Null,
    ])));
    expect_code(
        service.append(&instance_id, &stream_id, too_many_items),
        RuntimeErrorCode::EventLogInvalid,
        "oversized array payload",
    );
    let too_deep = EventLogKind::UserInput(UserInputEvent::new(HostValue::Array(vec![
        HostValue::Array(vec![HostValue::Array(vec![HostValue::Null])]),
    ])));
    expect_code(
        service.append(&instance_id, &stream_id, too_deep),
        RuntimeErrorCode::EventLogInvalid,
        "oversized nesting",
    );
    assert_eq!(service.latest_sequence(&instance_id, &stream_id), None);
    assert!(service
        .read_events(&instance_id, &stream_id, None, 8)
        .is_ok());

    let accepted = expect_ok(
        service.append(&instance_id, &stream_id, sample_message()),
        "valid append after rejections",
    );
    assert_eq!(accepted.sequence(), EventSequence::FIRST);
    assert_eq!(accepted.event_id().value(), 1);
    let after_invalid = EventLogKind::Message(MessageEvent::new(HostValue::String(oversized_text)));
    expect_code(
        service.append(&instance_id, &stream_id, after_invalid),
        RuntimeErrorCode::EventLogInvalid,
        "rejected append after valid entry",
    );
    let second = expect_ok(
        service.append(&instance_id, &stream_id, sample_user_input()),
        "second valid append",
    );
    assert_eq!(second.sequence(), sequence(2));
    assert_eq!(second.event_id().value(), 2);
}

#[test]
fn event_log_service_enforces_stream_instance_and_stored_entry_quotas() {
    let limits = expect_ok(
        EventLogLimits::new(ValueLimits::default(), 2, 2, 2, 3),
        "quota limits",
    );
    let service = expect_ok(EventLogService::in_memory_with_limits(limits), "service");
    let instance_id = instance(1);
    let alpha = stream("alpha");
    let beta = stream("beta");
    let gamma = stream("gamma");

    let first = expect_ok(
        service.append(&instance_id, &alpha, sample_message()),
        "alpha first",
    );
    let second = expect_ok(
        service.append(&instance_id, &alpha, sample_tool_call()),
        "alpha second",
    );
    expect_code(
        service.append(&instance_id, &alpha, sample_user_input()),
        RuntimeErrorCode::EventLogFull,
        "per-stream quota",
    );
    assert_eq!(
        service.latest_sequence(&instance_id, &alpha),
        Some(second.sequence())
    );
    assert_eq!(
        service
            .read_events(&instance_id, &alpha, None, 2)
            .map(|entries| entries.len()),
        Ok(2)
    );

    expect_ok(
        service.append(&instance_id, &beta, sample_user_input()),
        "beta first",
    );
    expect_code(
        service.append(&instance_id, &gamma, sample_user_input()),
        RuntimeErrorCode::EventLogFull,
        "per-instance stream quota",
    );
    expect_code(
        service.append(&instance_id, &beta, sample_message()),
        RuntimeErrorCode::EventLogFull,
        "global stored entry quota",
    );
    let metadata = match service.stream_metadata(&instance_id, &alpha) {
        Some(metadata) => metadata,
        None => panic!("alpha metadata must remain after quota rejection"),
    };
    assert_eq!(metadata.entry_count(), 2);
    assert_eq!(metadata.latest_event_id(), Some(second.event_id()));
    assert_eq!(first.sequence(), EventSequence::FIRST);
    assert_eq!(service.list_streams(&instance_id).len(), 2);
}

#[test]
fn event_log_limits_validate_every_bound() {
    let default = EventLogLimits::default();
    assert!(default.validate().is_ok());
    assert_eq!(
        default.max_entries_per_stream(),
        EventLogLimits::DEFAULT_MAX_ENTRIES_PER_STREAM
    );
    assert_eq!(
        default.max_streams_per_instance(),
        EventLogLimits::DEFAULT_MAX_STREAMS_PER_INSTANCE
    );
    assert_eq!(
        default.max_read_entries(),
        EventLogLimits::DEFAULT_MAX_READ_ENTRIES
    );
    assert_eq!(
        default.max_stored_entries(),
        EventLogLimits::DEFAULT_MAX_STORED_ENTRIES
    );
    for (entries, streams, read, stored, context) in [
        (0, 1, 1, 1, "zero per-stream quota"),
        (1, 0, 1, 1, "zero stream quota"),
        (1, 1, 0, 1, "zero read limit"),
        (1, 1, 1, 0, "zero stored quota"),
    ] {
        expect_code(
            EventLogLimits::new(ValueLimits::default(), entries, streams, read, stored),
            RuntimeErrorCode::InvalidArgument,
            context,
        );
    }
    expect_code(
        EventLogLimits::new(ValueLimits::new(0, 1, 1), 1, 1, 1, 1),
        RuntimeErrorCode::InvalidArgument,
        "zero value limits",
    );
}

#[test]
fn event_log_service_recovery_rejects_sequence_and_identity_violations() {
    let instance_id = instance(1);
    let alpha = stream("alpha");
    let beta = stream("beta");
    let valid = vec![
        stored_entry(1, &instance_id, &alpha, 1, sample_message()),
        stored_entry(2, &instance_id, &alpha, 2, sample_tool_call()),
        stored_entry(3, &instance_id, &beta, 1, sample_user_input()),
    ];
    let store = Arc::new(ScriptedStore::new(valid));
    let service = match EventLogService::open(store, default_limits()) {
        Ok(service) => service,
        Err(error) => panic!("valid scripted store must recover: {error}"),
    };
    let next = expect_ok(
        service.append(&instance_id, &alpha, sample_workflow_transition()),
        "append after recovery",
    );
    assert_eq!(next.sequence(), sequence(3));
    assert_eq!(next.event_id().value(), 4);

    let bad_sequence_cases = vec![
        (
            vec![stored_entry(1, &instance_id, &alpha, 2, sample_message())],
            "sequence must start at one",
        ),
        (
            vec![
                stored_entry(1, &instance_id, &alpha, 1, sample_message()),
                stored_entry(2, &instance_id, &alpha, 3, sample_message()),
            ],
            "sequence gap",
        ),
        (
            vec![
                stored_entry(1, &instance_id, &alpha, 1, sample_message()),
                stored_entry(2, &instance_id, &alpha, 1, sample_message()),
            ],
            "duplicate sequence",
        ),
        (
            vec![
                stored_entry(1, &instance_id, &alpha, 1, sample_message()),
                stored_entry(1, &instance_id, &alpha, 2, sample_message()),
            ],
            "duplicate event id",
        ),
        (
            vec![
                stored_entry(2, &instance_id, &alpha, 1, sample_message()),
                stored_entry(1, &instance_id, &alpha, 2, sample_message()),
            ],
            "out-of-order event id",
        ),
    ];
    for (records, context) in bad_sequence_cases {
        let store = Arc::new(ScriptedStore::new(records));
        expect_code(
            EventLogService::open(store, default_limits()),
            RuntimeErrorCode::EventLogInvalid,
            context,
        );
    }

    let oversized_store = Arc::new(ScriptedStore::new(vec![
        stored_entry(1, &instance_id, &alpha, 1, sample_message()),
        stored_entry(2, &instance_id, &alpha, 2, sample_message()),
        stored_entry(3, &instance_id, &alpha, 3, sample_message()),
    ]));
    let small_limits = expect_ok(
        EventLogLimits::new(ValueLimits::default(), 4, 4, 4, 2),
        "small stored limit",
    );
    expect_code(
        EventLogService::open(oversized_store, small_limits),
        RuntimeErrorCode::EventLogFull,
        "stored entry quota during recovery",
    );
}

#[test]
fn event_log_service_keeps_state_when_storage_append_fails() {
    let store = Arc::new(ToggleStore::new());
    let store_port: Arc<dyn EventLogStore> = store.clone();
    let service = match EventLogService::open(store_port, default_limits()) {
        Ok(service) => service,
        Err(error) => panic!("toggle store must open empty: {error}"),
    };
    let instance_id = instance(1);
    let stream_id = stream("alpha");
    let first = expect_ok(
        service.append(&instance_id, &stream_id, sample_message()),
        "first append",
    );
    store.fail_next();
    expect_code(
        service.append(&instance_id, &stream_id, sample_user_input()),
        RuntimeErrorCode::EventLogUnavailable,
        "failed store append",
    );
    assert_eq!(
        service.latest_sequence(&instance_id, &stream_id),
        Some(first.sequence())
    );
    assert_eq!(
        service
            .read_events(&instance_id, &stream_id, None, 4)
            .map(|entries| entries.len()),
        Ok(1)
    );
    let second = expect_ok(
        service.append(&instance_id, &stream_id, sample_user_input()),
        "append after failed store write",
    );
    assert_eq!(second.sequence(), sequence(2));
    assert_eq!(second.event_id().value(), 2);
    assert_eq!(store.load_entries(8).map(|entries| entries.len()), Ok(2));
}

#[test]
fn event_log_concurrent_appends_produce_unique_contiguous_sequences() {
    let service = Arc::new(EventLogService::in_memory());
    let instance_id = instance(1);
    let stream_id = stream("concurrent");
    let barrier = Arc::new(Barrier::new(4));
    let results: Mutex<Vec<EventLogEntry>> = Mutex::new(Vec::new());
    thread::scope(|scope| {
        let mut handles = Vec::new();
        for worker in 0..4 {
            let service = Arc::clone(&service);
            let barrier = Arc::clone(&barrier);
            let instance_id = instance_id.clone();
            let stream_id = stream_id.clone();
            let results = &results;
            handles.push(scope.spawn(move || {
                let _ = barrier.wait();
                for index in 0..10 {
                    let kind = EventLogKind::UserInput(UserInputEvent::new(HostValue::String(
                        format!("worker-{worker}-{index}"),
                    )));
                    let entry = match service.append(&instance_id, &stream_id, kind) {
                        Ok(entry) => entry,
                        Err(error) => panic!("concurrent append failed: {error}"),
                    };
                    lock(results).push(entry);
                }
            }));
        }
        for handle in handles {
            if handle.join().is_err() {
                panic!("concurrent append worker panicked");
            }
        }
    });
    let collected = lock(&results);
    assert_eq!(collected.len(), 40);
    let mut sequences: Vec<u64> = collected
        .iter()
        .map(|entry| entry.sequence().get())
        .collect();
    sequences.sort_unstable();
    let expected: Vec<u64> = (1..=40).collect();
    assert_eq!(sequences, expected);
    let mut ids: Vec<u64> = collected
        .iter()
        .map(|entry| entry.event_id().value())
        .collect();
    ids.sort_unstable();
    let expected_ids: Vec<u64> = (1..=40).collect();
    assert_eq!(ids, expected_ids);
    drop(collected);

    let entries = expect_ok(
        service.read_events(&instance_id, &stream_id, None, 64),
        "read concurrent log",
    );
    assert_eq!(entries.len(), 40);
    let mut previous_id = 0u64;
    for (position, entry) in entries.iter().enumerate() {
        assert_eq!(entry.sequence().get(), position as u64 + 1);
        assert!(entry.event_id().value() > previous_id);
        previous_id = entry.event_id().value();
    }
}

#[test]
fn file_event_log_store_reopens_with_preserved_sequences_and_ids() {
    let temp = TempRoot::new("reopen");
    let store = match FileEventLogStore::open(temp.path()) {
        Ok(store) => store,
        Err(error) => panic!("file store open: {error}"),
    };
    assert_eq!(store.root(), temp.path());
    assert_eq!(
        store.log_path().file_name().and_then(|name| name.to_str()),
        Some(FileEventLogStore::FILE_NAME)
    );
    let log_path = store.log_path().to_path_buf();
    drop(store);

    let first_instance = instance(1);
    let second_instance = instance(2);
    let alpha = stream("alpha");
    let beta = stream("beta");
    {
        let service = match EventLogService::open_file(temp.path(), default_limits()) {
            Ok(service) => service,
            Err(error) => panic!("first open_file: {error}"),
        };
        expect_ok(
            service.append(&first_instance, &alpha, sample_message()),
            "alpha first",
        );
        expect_ok(
            service.append(&first_instance, &alpha, sample_tool_call()),
            "alpha second",
        );
        expect_ok(
            service.append(&first_instance, &beta, sample_user_input()),
            "beta first",
        );
        expect_ok(
            service.append(&second_instance, &alpha, sample_user_input()),
            "second instance first",
        );
    }
    match fs::metadata(&log_path) {
        Ok(metadata) => assert!(metadata.len() > 0, "durable log file must contain records"),
        Err(error) => panic!("durable log metadata: {error}"),
    }

    let service = match EventLogService::open_file(temp.path(), default_limits()) {
        Ok(service) => service,
        Err(error) => panic!("reopen_file: {error}"),
    };
    let alpha_entries = expect_ok(
        service.read_events(&first_instance, &alpha, None, 8),
        "read recovered alpha",
    );
    assert_eq!(alpha_entries.len(), 2);
    assert_eq!(alpha_entries[0].sequence(), EventSequence::FIRST);
    assert_eq!(alpha_entries[1].sequence(), sequence(2));
    assert_eq!(alpha_entries[0].event_id().value(), 1);
    assert_eq!(alpha_entries[1].event_id().value(), 2);
    assert_eq!(
        service.latest_sequence(&first_instance, &alpha),
        Some(sequence(2))
    );
    let beta_entries = expect_ok(
        service.read_events(&first_instance, &beta, None, 8),
        "read recovered beta",
    );
    assert_eq!(beta_entries.len(), 1);
    assert_eq!(beta_entries[0].sequence(), EventSequence::FIRST);
    assert_eq!(beta_entries[0].event_id().value(), 3);
    let foreign_entries = expect_ok(
        service.read_events(&second_instance, &alpha, None, 8),
        "read recovered foreign instance",
    );
    assert_eq!(foreign_entries.len(), 1);
    assert_eq!(foreign_entries[0].event_id().value(), 4);

    let continued = expect_ok(
        service.append(&first_instance, &alpha, sample_workflow_transition()),
        "append after reopen",
    );
    assert_eq!(continued.sequence(), sequence(3));
    assert_eq!(continued.event_id().value(), 5);
    drop(service);

    let reopened = match EventLogService::open_file(temp.path(), default_limits()) {
        Ok(service) => service,
        Err(error) => panic!("second reopen_file: {error}"),
    };
    let entries = expect_ok(
        reopened.read_events(&first_instance, &alpha, Some(sequence(2)), 8),
        "read after second reopen",
    );
    assert_eq!(entries, vec![continued]);
}

#[test]
fn file_event_log_store_creates_missing_root_directory() {
    let temp = TempRoot::new("nested");
    let nested = temp.path().join("nested").join("event-log");
    let service = match EventLogService::open_file(&nested, default_limits()) {
        Ok(service) => service,
        Err(error) => panic!("open nested root: {error}"),
    };
    expect_ok(
        service.append(&instance(1), &stream("alpha"), sample_message()),
        "append into nested root",
    );
    let log_path = nested.join(FileEventLogStore::FILE_NAME);
    assert!(log_path.is_file(), "nested log file must be created");
}

#[test]
fn file_event_log_store_rejects_an_unusable_root() {
    let temp = TempRoot::new("bad-root");
    let file_path = temp.path().join("not-a-directory");
    if let Err(error) = fs::write(&file_path, "not a directory") {
        panic!("cannot create non-directory test root: {error}");
    }
    expect_code(
        EventLogService::open_file(&file_path, default_limits()),
        RuntimeErrorCode::EventLogUnavailable,
        "root path that is a regular file",
    );
}

#[test]
fn file_event_log_recovery_is_fail_closed_for_torn_and_corrupt_tails() {
    let cases: [(&str, &str, RuntimeErrorCode, &str); 3] = [
        (
            "torn",
            "{\"version\":\"eventlog/v1\"",
            RuntimeErrorCode::EventLogInvalid,
            "torn tail",
        ),
        (
            "corrupt",
            "not-json\n",
            RuntimeErrorCode::EventLogInvalid,
            "corrupt complete record",
        ),
        (
            "empty",
            "\n",
            RuntimeErrorCode::EventLogInvalid,
            "empty record line",
        ),
    ];
    for (label, suffix, code, context) in cases {
        let temp = TempRoot::new(label);
        let log_path = temp.path().join(FileEventLogStore::FILE_NAME);
        {
            let service = match EventLogService::open_file(temp.path(), default_limits()) {
                Ok(service) => service,
                Err(error) => panic!("open baseline for {label}: {error}"),
            };
            expect_ok(
                service.append(&instance(1), &stream("alpha"), sample_message()),
                "baseline append",
            );
        }
        append_raw(&log_path, suffix);
        let error = expect_error(
            EventLogService::open_file(temp.path(), default_limits()),
            context,
        );
        assert_eq!(error.code(), code, "{context}: unexpected error code");
        let content = match fs::read_to_string(&log_path) {
            Ok(content) => content,
            Err(error) => panic!("read corrupted log for {label}: {error}"),
        };
        assert!(
            content.ends_with(suffix),
            "{context}: recovery must not truncate or rewrite the stored log"
        );
    }
}

#[test]
fn file_event_log_recovery_rejects_unsupported_versions_gaps_and_bad_kinds() {
    let instance_id = instance(1);
    let alpha = stream("alpha");
    let codec = EventLogJsonCodec::new();

    let raw_cases: [(&str, String, RuntimeErrorCode, &str); 3] = [
        (
            "wrong-version",
            format!(
                "{{\"version\":\"eventlog/v2\",\"event_id\":2,\"instance_id\":\"{}\",\"stream_id\":\"alpha\",\"sequence\":2,\"kind\":\"message\",\"payload\":null}}\n",
                instance_id.as_str()
            ),
            RuntimeErrorCode::EventLogUnsupported,
            "unsupported stored version",
        ),
        (
            "transient-kind",
            format!(
                "{{\"version\":\"eventlog/v1\",\"event_id\":2,\"instance_id\":\"{}\",\"stream_id\":\"alpha\",\"sequence\":2,\"kind\":\"token_delta\",\"payload\":null}}\n",
                instance_id.as_str()
            ),
            RuntimeErrorCode::EventLogInvalid,
            "transient token delta kind",
        ),
        (
            "unknown-kind",
            format!(
                "{{\"version\":\"eventlog/v1\",\"event_id\":2,\"instance_id\":\"{}\",\"stream_id\":\"alpha\",\"sequence\":2,\"kind\":\"agent_event\",\"payload\":null}}\n",
                instance_id.as_str()
            ),
            RuntimeErrorCode::EventLogInvalid,
            "unknown stored kind",
        ),
    ];
    for (label, raw, code, context) in raw_cases {
        let temp = TempRoot::new(label);
        let log_path = temp.path().join(FileEventLogStore::FILE_NAME);
        {
            let service = match EventLogService::open_file(temp.path(), default_limits()) {
                Ok(service) => service,
                Err(error) => panic!("open baseline for {label}: {error}"),
            };
            expect_ok(
                service.append(&instance_id, &alpha, sample_message()),
                "baseline append",
            );
        }
        append_raw(&log_path, &raw);
        expect_code(
            EventLogService::open_file(temp.path(), default_limits()),
            code,
            context,
        );
    }

    let encoded_cases: [(&str, EventLogEntry, RuntimeErrorCode, &str); 3] = [
        (
            "sequence-gap",
            stored_entry(2, &instance_id, &alpha, 3, sample_message()),
            RuntimeErrorCode::EventLogInvalid,
            "stored sequence gap",
        ),
        (
            "duplicate-sequence",
            stored_entry(2, &instance_id, &alpha, 1, sample_message()),
            RuntimeErrorCode::EventLogInvalid,
            "stored duplicate sequence",
        ),
        (
            "duplicate-event-id",
            stored_entry(1, &instance_id, &alpha, 2, sample_message()),
            RuntimeErrorCode::EventLogInvalid,
            "stored duplicate event id",
        ),
    ];
    for (label, entry, code, context) in encoded_cases {
        let temp = TempRoot::new(label);
        let log_path = temp.path().join(FileEventLogStore::FILE_NAME);
        {
            let service = match EventLogService::open_file(temp.path(), default_limits()) {
                Ok(service) => service,
                Err(error) => panic!("open baseline for {label}: {error}"),
            };
            expect_ok(
                service.append(&instance_id, &alpha, sample_message()),
                "baseline append",
            );
        }
        let raw = expect_ok(codec.encode(&entry), "encode invalid stored entry");
        append_raw(&log_path, &format!("{raw}\n"));
        expect_code(
            EventLogService::open_file(temp.path(), default_limits()),
            code,
            context,
        );
    }
}

#[test]
fn event_log_json_codec_round_trips_closed_kinds_and_rejects_invalid_records() {
    let codec = EventLogJsonCodec::new();
    let instance_id = instance(3);
    let stream_id = stream("codec");
    let kinds = sample_kinds();
    for (index, kind) in kinds.iter().enumerate() {
        let entry = stored_entry(
            index as u64 + 1,
            &instance_id,
            &stream_id,
            index as u64 + 1,
            kind.clone(),
        );
        let encoded = expect_ok(codec.encode(&entry), "encode entry");
        assert!(!encoded.contains('\n'), "records are single-line JSON");
        let decoded = expect_ok(codec.decode(&encoded), "decode entry");
        assert_eq!(decoded, entry);
    }
    let rich_payload = HostValue::Array(vec![
        HostValue::Null,
        HostValue::Bool(true),
        HostValue::Integer(-7),
        HostValue::Float(1.5),
        HostValue::String("text".to_owned()),
    ]);
    let rich_entry = stored_entry(
        99,
        &instance_id,
        &stream_id,
        1,
        EventLogKind::Message(MessageEvent::new(rich_payload)),
    );
    let encoded = expect_ok(codec.encode(&rich_entry), "encode rich message");
    assert_eq!(
        expect_ok(codec.decode(&encoded), "decode rich message"),
        rich_entry
    );

    let wrong_version = encoded.replace("eventlog/v1", "eventlog/v2");
    expect_code(
        codec.decode(&wrong_version),
        RuntimeErrorCode::EventLogUnsupported,
        "unsupported decoded version",
    );
    let zero_id = encoded.replace("\"event_id\":99", "\"event_id\":0");
    expect_code(
        codec.decode(&zero_id),
        RuntimeErrorCode::EventLogInvalid,
        "zero decoded event id",
    );
    let zero_sequence = encoded.replace("\"sequence\":1", "\"sequence\":0");
    expect_code(
        codec.decode(&zero_sequence),
        RuntimeErrorCode::EventLogInvalid,
        "zero decoded sequence",
    );
    let transient_kind = encoded.replace("\"kind\":\"message\"", "\"kind\":\"token_delta\"");
    expect_code(
        codec.decode(&transient_kind),
        RuntimeErrorCode::EventLogInvalid,
        "decoded transient kind",
    );
    let duplicate_field = encoded.replace(
        "\"kind\":\"message\"",
        "\"kind\":\"message\",\"kind\":\"message\"",
    );
    expect_code(
        codec.decode(&duplicate_field),
        RuntimeErrorCode::EventLogInvalid,
        "duplicate decoded field",
    );
    let extra_field = encoded.replace(
        "\"kind\":\"message\"",
        "\"kind\":\"message\",\"persona\":\"x\"",
    );
    expect_code(
        codec.decode(&extra_field),
        RuntimeErrorCode::EventLogInvalid,
        "unknown decoded field",
    );
    expect_code(
        codec.decode("{\"version\":\"eventlog/v1\"}"),
        RuntimeErrorCode::EventLogInvalid,
        "missing decoded fields",
    );

    let run_status = stored_entry(9, &instance_id, &stream_id, 1, sample_run_status());
    let run_encoded = expect_ok(codec.encode(&run_status), "encode run status");
    let unknown_state = run_encoded.replace("\"state\":\"completed\"", "\"state\":\"paused\"");
    expect_code(
        codec.decode(&unknown_state),
        RuntimeErrorCode::EventLogInvalid,
        "unknown decoded run state",
    );

    let non_finite = stored_entry(
        10,
        &instance_id,
        &stream_id,
        1,
        EventLogKind::Message(MessageEvent::new(HostValue::Float(f64::INFINITY))),
    );
    expect_code(
        codec.encode(&non_finite),
        RuntimeErrorCode::EventLogInvalid,
        "non-finite encode",
    );
    let tiny_codec = match EventLogJsonCodec::with_value_limits(ValueLimits::new(2, 4, 4)) {
        Ok(codec) => codec,
        Err(error) => panic!("tiny codec: {error}"),
    };
    let oversized_entry = stored_entry(
        11,
        &instance_id,
        &stream_id,
        1,
        EventLogKind::Message(MessageEvent::new(HostValue::String("toolong".to_owned()))),
    );
    expect_code(
        tiny_codec.encode(&oversized_entry),
        RuntimeErrorCode::EventLogInvalid,
        "oversized encode",
    );
    let large_encoded = expect_ok(
        codec.encode(&oversized_entry),
        "encode large entry with default limits",
    );
    expect_code(
        tiny_codec.decode(&large_encoded),
        RuntimeErrorCode::EventLogInvalid,
        "oversized decode",
    );
    expect_code(
        EventLogJsonCodec::with_value_limits(ValueLimits::new(0, 1, 1)),
        RuntimeErrorCode::InvalidArgument,
        "zero codec limits",
    );
}

#[test]
fn event_log_json_codec_and_recovery_reject_over_deep_json_without_stack_overflow() {
    let codec = EventLogJsonCodec::new();
    let deep_array = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    let error = expect_error(codec.decode(&deep_array), "deep JSON record");
    assert_eq!(error.code(), RuntimeErrorCode::EventLogInvalid);
    assert!(
        error.message().contains("nesting"),
        "the nesting reason was lost: {}",
        error.message()
    );

    let deep_payload_record = format!(
        "{{\"version\":\"eventlog/v1\",\"event_id\":1,\"instance_id\":\"{}\",\"stream_id\":\"deep\",\"sequence\":1,\"kind\":\"message\",\"payload\":{}{}}}",
        instance(1).as_str(),
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    assert!(
        deep_payload_record.len() <= EventLogJsonCodec::MAX_RECORD_BYTES,
        "the deep test record must fit the documented line bound"
    );
    let error = expect_error(
        codec.decode(&deep_payload_record),
        "deep payload JSON record",
    );
    assert_eq!(error.code(), RuntimeErrorCode::EventLogInvalid);
    assert!(
        error.message().contains("nesting"),
        "the nesting reason was lost: {}",
        error.message()
    );

    let instance_id = instance(1);
    let stream_id = stream("deep");
    let mut payload = HostValue::Null;
    for _ in 0..ValueLimits::default().max_depth {
        payload = HostValue::Array(vec![payload]);
    }
    let nested_entry = stored_entry(
        1,
        &instance_id,
        &stream_id,
        1,
        EventLogKind::Message(MessageEvent::new(payload)),
    );
    let encoded = expect_ok(codec.encode(&nested_entry), "encode bounded nested payload");
    assert_eq!(
        expect_ok(codec.decode(&encoded), "decode bounded nested payload"),
        nested_entry,
        "payloads within the value depth limit must still round-trip"
    );

    let temp = TempRoot::new("deep-json");
    let log_path = temp.path().join(FileEventLogStore::FILE_NAME);
    {
        let service = match EventLogService::open_file(temp.path(), default_limits()) {
            Ok(service) => service,
            Err(error) => panic!("open baseline for deep JSON: {error}"),
        };
        expect_ok(
            service.append(&instance_id, &stream_id, sample_message()),
            "baseline append",
        );
    }
    append_raw(&log_path, &format!("{deep_payload_record}\n"));
    let error = expect_error(
        EventLogService::open_file(temp.path(), default_limits()),
        "recover log with deep JSON line",
    );
    assert_eq!(error.code(), RuntimeErrorCode::EventLogInvalid);
    assert!(
        error.message().contains("nesting"),
        "the nesting reason was lost during recovery: {}",
        error.message()
    );
}

#[test]
fn event_log_payloads_enforce_whole_value_budgets_consistently() {
    let value_limits = ValueLimits {
        max_total_values: 3,
        max_total_string_bytes: 4,
        ..ValueLimits::default()
    };
    let codec = match EventLogJsonCodec::with_value_limits(value_limits) {
        Ok(codec) => codec,
        Err(error) => panic!("codec with whole-value budgets: {error}"),
    };
    let instance_id = instance(1);
    let stream_id = stream("budget");
    let too_many_values = stored_entry(
        1,
        &instance_id,
        &stream_id,
        1,
        EventLogKind::Message(MessageEvent::new(HostValue::Array(vec![
            HostValue::Null,
            HostValue::Null,
            HostValue::Null,
        ]))),
    );
    expect_code(
        codec.encode(&too_many_values),
        RuntimeErrorCode::EventLogInvalid,
        "encode total value budget",
    );
    let too_many_bytes = stored_entry(
        2,
        &instance_id,
        &stream_id,
        2,
        EventLogKind::Message(MessageEvent::new(HostValue::String("hello".to_owned()))),
    );
    expect_code(
        codec.encode(&too_many_bytes),
        RuntimeErrorCode::EventLogInvalid,
        "encode total string byte budget",
    );
    let limits = match EventLogLimits::new(value_limits, 8, 4, 8, 16) {
        Ok(limits) => limits,
        Err(error) => panic!("event log limits with whole-value budgets: {error}"),
    };
    let service = match EventLogService::in_memory_with_limits(limits) {
        Ok(service) => service,
        Err(error) => panic!("service with whole-value budgets: {error}"),
    };
    expect_code(
        service.append(
            &instance_id,
            &stream_id,
            EventLogKind::Message(MessageEvent::new(HostValue::Array(vec![
                HostValue::Null,
                HostValue::Null,
                HostValue::Null,
            ]))),
        ),
        RuntimeErrorCode::EventLogInvalid,
        "append total value budget",
    );
    expect_code(
        service.append(
            &instance_id,
            &stream_id,
            EventLogKind::Message(MessageEvent::new(HostValue::String("hello".to_owned()))),
        ),
        RuntimeErrorCode::EventLogInvalid,
        "append total string byte budget",
    );
}

#[test]
fn event_log_vocabulary_stays_generic_without_chat_or_agent_kinds() {
    let spellings: Vec<&str> = sample_kinds().iter().map(EventLogKind::as_str).collect();
    assert_eq!(spellings.len(), 6);
    for spelling in spellings {
        for forbidden in ["chat", "agent", "persona", "delta", "chunk", "progress"] {
            assert!(
                !spelling.contains(forbidden),
                "generic event log kind `{spelling}` must not encode `{forbidden}` semantics"
            );
        }
    }
    let store = MemoryEventLogStore::new();
    let entry = stored_entry(1, &instance(1), &stream("alpha"), 1, sample_message());
    expect_ok(store.append_entry(&entry), "memory store append");
    assert_eq!(store.load_entries(1).map(|entries| entries.len()), Ok(1));
    expect_code(
        store.load_entries(0),
        RuntimeErrorCode::EventLogFull,
        "memory store load limit",
    );
}
