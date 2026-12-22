//! Unit tests for the generic `projection/v1` engine.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use freya_kernel::KernelName;

use crate::durable::{
    EventLogCodec, EventLogEntry, EventLogJsonCodec, EventLogKind, EventLogKindTag, EventLogLimits,
    EventLogRef, EventLogService, EventSequence, EventStreamId, LogEventId, MessageEvent,
    ProjectionApplyOutcome, ProjectionCheckpoint, ProjectionCursor, ProjectionEngine, ProjectionId,
    ProjectionLimits, ProjectionReconnectOutcome, ProjectionReconnectRequest, ProjectionReducer,
    ProjectionRevision, ProjectionSnapshot, ProjectionSpec, ProjectionUpdate,
    ProjectionUpdateOrder, ProjectionVersion, ToolCallEvent, UserInputEvent,
};
use crate::error::RuntimeErrorCode;
use crate::identity::AppInstanceId;
use crate::{HostValue, RuntimeError, ValueLimits};

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_code<T>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
    context: &str,
) -> RuntimeError {
    let error = match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    };
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(
        !error.message().is_empty(),
        "{context}: error message must not be empty"
    );
    error
}

fn instance(sequence: u64) -> AppInstanceId {
    AppInstanceId::from_name(KernelName::from_string(format!(
        "freya.projection.instance.{sequence}"
    )))
}

fn stream(value: &str) -> EventStreamId {
    expect_ok(EventStreamId::new(value), "valid event stream id")
}

fn projection(value: &str) -> ProjectionId {
    expect_ok(ProjectionId::new(value), "valid projection id")
}

fn sequence(value: u64) -> EventSequence {
    match EventSequence::new(value) {
        Some(sequence) => sequence,
        None => panic!("test sequence must be non-zero"),
    }
}

fn event_id(value: u64) -> LogEventId {
    match LogEventId::new(value) {
        Some(id) => id,
        None => panic!("test event id must be non-zero"),
    }
}

fn message(text: &str) -> EventLogKind {
    EventLogKind::Message(MessageEvent::new(HostValue::String(text.to_owned())))
}

fn tool_call(call_id: &str, tool: &str) -> EventLogKind {
    EventLogKind::ToolCall(expect_ok(
        ToolCallEvent::new(call_id, tool, HostValue::Null),
        "valid tool call event",
    ))
}

fn user_input(text: &str) -> EventLogKind {
    EventLogKind::UserInput(UserInputEvent::new(HostValue::String(text.to_owned())))
}

fn append(
    service: &EventLogService,
    instance_id: &AppInstanceId,
    stream_id: &EventStreamId,
    kind: EventLogKind,
) -> EventLogEntry {
    expect_ok(
        service.append(instance_id, stream_id, kind),
        "append durable event",
    )
}

fn read_all(
    service: &EventLogService,
    instance_id: &AppInstanceId,
    stream_id: &EventStreamId,
) -> Vec<EventLogEntry> {
    let page_size = service.limits().max_read_entries();
    let mut entries = Vec::new();
    let mut after = None;
    loop {
        let page = expect_ok(
            service.read_events(instance_id, stream_id, after, page_size),
            "read durable events",
        );
        if page.is_empty() {
            break;
        }
        let next_after = page.last().map(|entry| entry.sequence());
        entries.extend(page);
        after = next_after;
    }
    entries
}

fn transcript_spec() -> ProjectionSpec {
    ProjectionSpec::all_kinds(projection("test.transcript"))
}

fn transcript_reducer() -> Arc<dyn ProjectionReducer> {
    Arc::new(TranscriptReducer)
}

fn transcript_engine(
    service: Arc<EventLogService>,
    instance_id: &AppInstanceId,
    stream_id: &EventStreamId,
    spec: ProjectionSpec,
    limits: ProjectionLimits,
) -> ProjectionEngine {
    expect_ok(
        ProjectionEngine::new(
            service,
            spec,
            instance_id.clone(),
            stream_id.clone(),
            transcript_reducer(),
            limits,
        ),
        "projection engine",
    )
}

fn event_item(entry: &EventLogEntry) -> Result<HostValue, RuntimeError> {
    let data = match entry.kind() {
        EventLogKind::Message(event) => event.payload().clone(),
        EventLogKind::ToolCall(event) => HostValue::map(vec![
            (
                "call_id".to_owned(),
                HostValue::String(event.call_id().to_owned()),
            ),
            (
                "tool".to_owned(),
                HostValue::String(event.tool().to_owned()),
            ),
            ("arguments".to_owned(), event.arguments().clone()),
        ]),
        EventLogKind::ToolResult(event) => HostValue::map(vec![
            (
                "call_id".to_owned(),
                HostValue::String(event.call_id().to_owned()),
            ),
            ("payload".to_owned(), event.payload().clone()),
        ]),
        EventLogKind::UserInput(event) => event.payload().clone(),
        EventLogKind::WorkflowTransition(event) => HostValue::map(vec![
            (
                "from".to_owned(),
                HostValue::String(event.from().to_owned()),
            ),
            ("to".to_owned(), HostValue::String(event.to().to_owned())),
            ("payload".to_owned(), event.payload().clone()),
        ]),
        EventLogKind::RunStatusChange(event) => HostValue::map(vec![
            (
                "run_id".to_owned(),
                HostValue::String(event.run_id().to_string()),
            ),
            (
                "state".to_owned(),
                HostValue::String(event.state().as_str().to_owned()),
            ),
        ]),
    };
    Ok(HostValue::map(vec![
        (
            "sequence".to_owned(),
            HostValue::Integer(entry.sequence().get() as i64),
        ),
        (
            "kind".to_owned(),
            HostValue::String(entry.kind_tag().as_str().to_owned()),
        ),
        ("data".to_owned(), data),
    ]))
}

fn append_item(state: &HostValue, item: HostValue) -> Result<HostValue, RuntimeError> {
    let Some(items) = state.as_array() else {
        return Err(RuntimeError::new(
            RuntimeErrorCode::ProjectionInvalid,
            "test projection state must be an array",
        ));
    };
    let mut next = items.to_vec();
    next.push(item);
    Ok(HostValue::Array(next))
}

struct TranscriptReducer;

impl ProjectionReducer for TranscriptReducer {
    fn initial_state(&self) -> HostValue {
        HostValue::Array(Vec::new())
    }

    fn fold_event(
        &self,
        state: &HostValue,
        entry: &EventLogEntry,
    ) -> Result<HostValue, RuntimeError> {
        let item = event_item(entry)?;
        append_item(state, item)
    }

    fn apply_delta(
        &self,
        state: &HostValue,
        update: &ProjectionUpdate,
    ) -> Result<HostValue, RuntimeError> {
        append_item(state, update.delta().clone())
    }
}

struct RejectingReducer;

impl ProjectionReducer for RejectingReducer {
    fn initial_state(&self) -> HostValue {
        HostValue::Array(Vec::new())
    }

    fn fold_event(
        &self,
        _state: &HostValue,
        _entry: &EventLogEntry,
    ) -> Result<HostValue, RuntimeError> {
        Err(RuntimeError::new(
            RuntimeErrorCode::ProjectionInvalid,
            "test reducer rejected event",
        ))
    }

    fn apply_delta(
        &self,
        _state: &HostValue,
        _update: &ProjectionUpdate,
    ) -> Result<HostValue, RuntimeError> {
        Err(RuntimeError::new(
            RuntimeErrorCode::ProjectionInvalid,
            "test reducer rejected delta",
        ))
    }
}

struct OversizedInitialReducer;

impl ProjectionReducer for OversizedInitialReducer {
    fn initial_state(&self) -> HostValue {
        HostValue::String("x".repeat(64))
    }

    fn fold_event(
        &self,
        state: &HostValue,
        _entry: &EventLogEntry,
    ) -> Result<HostValue, RuntimeError> {
        Ok(state.clone())
    }

    fn apply_delta(
        &self,
        state: &HostValue,
        _update: &ProjectionUpdate,
    ) -> Result<HostValue, RuntimeError> {
        Ok(state.clone())
    }
}

fn update_for(projection_id: &ProjectionId, entry: &EventLogEntry) -> ProjectionUpdate {
    let delta = expect_ok(event_item(entry), "fold item for delta");
    ProjectionUpdate::new(projection_id.clone(), entry.reference(), delta)
}

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-projection-{label}-{}-{counter}",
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

#[test]
fn projection_engine_rebuilds_deterministically_in_stream_sequence_order() {
    let service = Arc::new(EventLogService::in_memory());
    let instance_id = instance(1);
    let alpha = stream("alpha");
    let beta = stream("beta");
    let first = append(&service, &instance_id, &alpha, message("one"));
    let beta_first = append(&service, &instance_id, &beta, user_input("other stream"));
    let second = append(
        &service,
        &instance_id,
        &alpha,
        tool_call("call-1", "search"),
    );
    let third = append(&service, &instance_id, &alpha, user_input("three"));
    let spec = transcript_spec();
    let limits = ProjectionLimits::default();
    let engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        limits,
    );

    assert_eq!(engine.spec(), &spec);
    assert_eq!(engine.instance_id(), &instance_id);
    assert_eq!(engine.stream_id(), &alpha);
    assert_eq!(engine.limits(), &limits);
    let initial = engine.snapshot();
    assert_eq!(initial.version(), ProjectionVersion::CURRENT);
    assert_eq!(initial.projection_id(), spec.id());
    assert_eq!(initial.instance_id(), &instance_id);
    assert_eq!(
        initial.checkpoint(),
        &ProjectionCheckpoint::new(
            ProjectionCursor::start(alpha.clone()),
            ProjectionRevision::INITIAL
        )
    );
    assert_eq!(initial.revision(), ProjectionRevision::INITIAL);
    assert_eq!(initial.state(), &HostValue::Array(Vec::new()));

    let rebuilt = expect_ok(engine.rebuild(), "first rebuild");
    assert_eq!(rebuilt.version(), ProjectionVersion::CURRENT);
    assert_eq!(rebuilt.revision(), ProjectionRevision::new(1));
    assert_eq!(
        rebuilt.cursor(),
        &ProjectionCursor::after(alpha.clone(), third.sequence())
    );
    assert_eq!(
        rebuilt.state(),
        &HostValue::Array(vec![
            expect_ok(event_item(&first), "first item"),
            expect_ok(event_item(&second), "second item"),
            expect_ok(event_item(&third), "third item"),
        ])
    );
    assert_eq!(engine.snapshot(), rebuilt);

    let second_rebuild = expect_ok(engine.rebuild(), "second rebuild");
    assert_eq!(second_rebuild.revision(), ProjectionRevision::new(2));
    assert_eq!(second_rebuild.cursor(), rebuilt.cursor());
    assert_eq!(second_rebuild.state(), rebuilt.state());
    assert_ne!(beta_first.stream_id(), &alpha);
    let rendering = format!("{engine:?}");
    assert!(rendering.contains("test.transcript"));
    assert!(rendering.contains("alpha"));
}

#[test]
fn projection_rebuild_and_incremental_delta_application_match_while_log_stays_source() {
    let service = Arc::new(EventLogService::in_memory());
    let instance_id = instance(2);
    let alpha = stream("conversation");
    let entries = [
        append(&service, &instance_id, &alpha, message("hello")),
        append(
            &service,
            &instance_id,
            &alpha,
            tool_call("call-1", "search"),
        ),
        append(&service, &instance_id, &alpha, user_input("continue")),
        append(&service, &instance_id, &alpha, message("done")),
    ];
    let spec = transcript_spec();
    let log_before = read_all(&service, &instance_id, &alpha);

    let full_engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let full = expect_ok(full_engine.rebuild(), "full rebuild");

    let incremental = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    for (index, entry) in entries.iter().enumerate() {
        let update = update_for(spec.id(), entry);
        let outcome = expect_ok(incremental.apply_update(&update), "apply ordered update");
        assert_eq!(outcome.order(), ProjectionUpdateOrder::Next);
        let ProjectionApplyOutcome::Applied(snapshot) = outcome else {
            panic!("expected an applied outcome");
        };
        assert_eq!(
            snapshot.revision(),
            ProjectionRevision::new(index as u64 + 1)
        );
        assert_eq!(
            snapshot.cursor(),
            &ProjectionCursor::after(alpha.clone(), entry.sequence())
        );
    }
    let incremental_snapshot = incremental.snapshot();
    assert_eq!(incremental_snapshot.state(), full.state());
    assert_eq!(incremental_snapshot.cursor(), full.cursor());
    assert_eq!(
        incremental_snapshot.checkpoint().stream_id(),
        full.checkpoint().stream_id()
    );
    assert_eq!(incremental_snapshot.revision(), ProjectionRevision::new(4));
    assert_eq!(full.revision(), ProjectionRevision::new(1));

    let last_update = update_for(spec.id(), &entries[3]);
    let duplicate = expect_ok(
        incremental.apply_update(&last_update),
        "duplicate latest update",
    );
    assert_eq!(duplicate.order(), ProjectionUpdateOrder::Duplicate);
    assert_eq!(duplicate.snapshot(), &incremental_snapshot);
    let replay_with_other_payload = ProjectionUpdate::new(
        spec.id().clone(),
        entries[3].reference(),
        HostValue::String("replayed".to_owned()),
    );
    let duplicate_replay = expect_ok(
        incremental.apply_update(&replay_with_other_payload),
        "duplicate update with different payload",
    );
    assert_eq!(duplicate_replay.order(), ProjectionUpdateOrder::Duplicate);
    assert_eq!(duplicate_replay.snapshot(), &incremental_snapshot);

    let stale_update = update_for(spec.id(), &entries[0]);
    let stale = expect_ok(incremental.apply_update(&stale_update), "stale update");
    assert_eq!(stale.order(), ProjectionUpdateOrder::Stale);
    assert_eq!(stale.snapshot(), &incremental_snapshot);
    assert_eq!(incremental.snapshot(), incremental_snapshot);
    assert_eq!(read_all(&service, &instance_id, &alpha), log_before);
}

#[test]
fn projection_spec_filters_unaccepted_kinds_while_cursor_tracks_all_entries() {
    let service = Arc::new(EventLogService::in_memory());
    let instance_id = instance(3);
    let alpha = stream("mixed");
    let spec = expect_ok(
        ProjectionSpec::new(projection("test.messages"), [EventLogKindTag::Message]),
        "message-only spec",
    );
    assert_eq!(spec.version(), ProjectionVersion::CURRENT);
    assert_eq!(spec.accepted_kinds(), &[EventLogKindTag::Message]);
    assert!(spec.accepts(EventLogKindTag::Message));
    assert!(!spec.accepts(EventLogKindTag::ToolCall));
    assert!(!spec.accepts(EventLogKindTag::UserInput));

    let entries = vec![
        append(&service, &instance_id, &alpha, message("one")),
        append(
            &service,
            &instance_id,
            &alpha,
            tool_call("call-1", "search"),
        ),
        append(&service, &instance_id, &alpha, user_input("ignored")),
        append(&service, &instance_id, &alpha, message("two")),
    ];

    let full_engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let full = expect_ok(full_engine.rebuild(), "filtered rebuild");
    let expected_state = HostValue::Array(vec![
        expect_ok(event_item(&entries[0]), "first accepted item"),
        expect_ok(event_item(&entries[3]), "second accepted item"),
    ]);
    assert_eq!(full.state(), &expected_state);
    assert_eq!(
        full.cursor(),
        &ProjectionCursor::after(alpha.clone(), entries[3].sequence())
    );

    let incremental = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    for entry in &entries {
        let update = update_for(spec.id(), entry);
        let outcome = expect_ok(incremental.apply_update(&update), "filtered update");
        assert_eq!(outcome.order(), ProjectionUpdateOrder::Next);
    }
    let incremental_snapshot = incremental.snapshot();
    assert_eq!(incremental_snapshot.state(), full.state());
    assert_eq!(incremental_snapshot.cursor(), full.cursor());
    assert_eq!(incremental_snapshot.revision(), ProjectionRevision::new(4));
}

#[test]
fn projection_apply_update_rejects_gaps_without_partial_state() {
    let service = Arc::new(EventLogService::in_memory());
    let instance_id = instance(4);
    let alpha = stream("gaps");
    let entries = [
        append(&service, &instance_id, &alpha, message("one")),
        append(&service, &instance_id, &alpha, message("two")),
        append(&service, &instance_id, &alpha, message("three")),
    ];
    let spec = transcript_spec();
    let engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let initial = engine.snapshot();
    let second_update = update_for(spec.id(), &entries[1]);
    expect_code(
        engine.apply_update(&second_update),
        RuntimeErrorCode::ProjectionRequiresRebuild,
        "gap from initial cursor",
    );
    assert_eq!(engine.snapshot(), initial);

    let first_update = update_for(spec.id(), &entries[0]);
    expect_ok(engine.apply_update(&first_update), "apply first");
    let after_first = engine.snapshot();
    let third_update = update_for(spec.id(), &entries[2]);
    expect_code(
        engine.apply_update(&third_update),
        RuntimeErrorCode::ProjectionRequiresRebuild,
        "gap after first sequence",
    );
    assert_eq!(engine.snapshot(), after_first);

    let second_outcome = expect_ok(
        engine.apply_update(&second_update),
        "apply second after gap rejection",
    );
    assert_eq!(second_outcome.order(), ProjectionUpdateOrder::Next);
    assert_eq!(engine.snapshot().revision(), ProjectionRevision::new(2));
    let third_outcome = expect_ok(
        engine.apply_update(&third_update),
        "apply third after second",
    );
    assert_eq!(third_outcome.order(), ProjectionUpdateOrder::Next);
    assert_eq!(
        engine.snapshot().cursor(),
        &ProjectionCursor::after(alpha, sequence(3))
    );
}

#[test]
fn projection_apply_update_rejects_foreign_envelopes_and_source_mismatches() {
    let service = Arc::new(EventLogService::in_memory());
    let instance_id = instance(5);
    let other_instance = instance(99);
    let alpha = stream("alpha");
    let beta = stream("beta");
    let entries = [
        append(&service, &instance_id, &alpha, message("one")),
        append(
            &service,
            &instance_id,
            &alpha,
            tool_call("call-1", "search"),
        ),
        append(&service, &instance_id, &alpha, user_input("three")),
    ];
    let spec = transcript_spec();
    let engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    expect_ok(
        engine.apply_update(&update_for(spec.id(), &entries[0])),
        "apply first",
    );
    let before = engine.snapshot();

    let foreign_projection = ProjectionUpdate::new(
        projection("test.other"),
        entries[1].reference(),
        HostValue::Null,
    );
    expect_code(
        engine.apply_update(&foreign_projection),
        RuntimeErrorCode::ProjectionInvalid,
        "foreign projection update",
    );
    let foreign_instance = ProjectionUpdate::new(
        spec.id().clone(),
        EventLogRef::new(
            entries[1].event_id(),
            other_instance,
            alpha.clone(),
            entries[1].sequence(),
            entries[1].kind_tag(),
        ),
        HostValue::Null,
    );
    expect_code(
        engine.apply_update(&foreign_instance),
        RuntimeErrorCode::ProjectionInvalid,
        "foreign instance update",
    );
    let foreign_stream = ProjectionUpdate::new(
        spec.id().clone(),
        EventLogRef::new(
            entries[1].event_id(),
            instance_id.clone(),
            beta,
            entries[1].sequence(),
            entries[1].kind_tag(),
        ),
        HostValue::Null,
    );
    expect_code(
        engine.apply_update(&foreign_stream),
        RuntimeErrorCode::ProjectionInvalid,
        "foreign stream update",
    );

    let wrong_event_id = ProjectionUpdate::new(
        spec.id().clone(),
        EventLogRef::new(
            event_id(entries[1].event_id().value() + 1000),
            instance_id.clone(),
            alpha.clone(),
            entries[1].sequence(),
            entries[1].kind_tag(),
        ),
        HostValue::Null,
    );
    expect_code(
        engine.apply_update(&wrong_event_id),
        RuntimeErrorCode::ProjectionInvalid,
        "wrong source event id",
    );
    let wrong_kind = ProjectionUpdate::new(
        spec.id().clone(),
        EventLogRef::new(
            entries[1].event_id(),
            instance_id.clone(),
            alpha.clone(),
            entries[1].sequence(),
            EventLogKindTag::Message,
        ),
        HostValue::Null,
    );
    expect_code(
        engine.apply_update(&wrong_kind),
        RuntimeErrorCode::ProjectionInvalid,
        "wrong source kind",
    );
    assert_eq!(engine.snapshot(), before);

    let missing_stream = stream("missing");
    let missing_engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &missing_stream,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let missing_source = ProjectionUpdate::new(
        spec.id().clone(),
        EventLogRef::new(
            event_id(1),
            instance_id.clone(),
            missing_stream,
            EventSequence::FIRST,
            EventLogKindTag::Message,
        ),
        HostValue::Null,
    );
    expect_code(
        missing_engine.apply_update(&missing_source),
        RuntimeErrorCode::ProjectionInvalid,
        "missing durable source event",
    );
    assert_eq!(
        missing_engine.snapshot().revision(),
        ProjectionRevision::INITIAL
    );
}

#[test]
fn projection_limits_enforce_bounded_values_specs_and_reducer_outputs() {
    let default_limits = ProjectionLimits::default();
    assert!(default_limits.validate().is_ok());
    assert_eq!(
        default_limits.max_read_entries(),
        ProjectionLimits::DEFAULT_MAX_READ_ENTRIES
    );
    assert_eq!(
        default_limits.max_update_history(),
        ProjectionLimits::DEFAULT_MAX_UPDATE_HISTORY
    );
    assert_eq!(default_limits.value_limits(), &ValueLimits::default());
    expect_code(
        ProjectionLimits::new(ValueLimits::default(), 0, 1),
        RuntimeErrorCode::InvalidArgument,
        "zero projection read limit",
    );
    expect_code(
        ProjectionLimits::new(ValueLimits::default(), 1, 0),
        RuntimeErrorCode::InvalidArgument,
        "zero projection history limit",
    );
    expect_code(
        ProjectionLimits::new(ValueLimits::new(0, 1, 1), 1, 1),
        RuntimeErrorCode::InvalidArgument,
        "zero projection value limits",
    );
    expect_code(
        ProjectionSpec::new(
            projection("test.duplicate"),
            [EventLogKindTag::Message, EventLogKindTag::Message],
        ),
        RuntimeErrorCode::InvalidArgument,
        "duplicate accepted kind",
    );
    let sorted = expect_ok(
        ProjectionSpec::new(
            projection("test.sorted"),
            [EventLogKindTag::UserInput, EventLogKindTag::Message],
        ),
        "unsorted accepted kinds",
    );
    assert_eq!(
        sorted.accepted_kinds(),
        &[EventLogKindTag::Message, EventLogKindTag::UserInput]
    );

    let log_limits = expect_ok(
        EventLogLimits::new(ValueLimits::new(4, 8, 64), 16, 4, 8, 32),
        "log limits",
    );
    let service = Arc::new(expect_ok(
        EventLogService::in_memory_with_limits(log_limits),
        "bounded service",
    ));
    let instance_id = instance(6);
    let alpha = stream("bounded");
    let entries = [
        append(&service, &instance_id, &alpha, message("a")),
        append(&service, &instance_id, &alpha, message("b")),
        append(&service, &instance_id, &alpha, message("c")),
        append(&service, &instance_id, &alpha, message("d")),
    ];
    let spec = transcript_spec();
    let projection_limits = expect_ok(
        ProjectionLimits::new(ValueLimits::new(4, 3, 16), 8, 4),
        "projection limits",
    );
    let engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        projection_limits,
    );
    let initial = engine.snapshot();
    expect_code(
        engine.rebuild(),
        RuntimeErrorCode::ProjectionInvalid,
        "rebuild state exceeding item bound",
    );
    assert_eq!(engine.snapshot(), initial);

    for entry in &entries[..3] {
        expect_ok(
            engine.apply_update(&update_for(spec.id(), entry)),
            "apply bounded update",
        );
    }
    let after_three = engine.snapshot();
    assert_eq!(after_three.revision(), ProjectionRevision::new(3));
    expect_code(
        engine.apply_update(&update_for(spec.id(), &entries[3])),
        RuntimeErrorCode::ProjectionInvalid,
        "delta-applied state exceeding item bound",
    );
    assert_eq!(engine.snapshot(), after_three);

    let oversized_delta = ProjectionUpdate::new(
        spec.id().clone(),
        entries[3].reference(),
        HostValue::String("x".repeat(40)),
    );
    expect_code(
        engine.apply_update(&oversized_delta),
        RuntimeErrorCode::ProjectionInvalid,
        "oversized delta string",
    );
    let non_finite_delta = ProjectionUpdate::new(
        spec.id().clone(),
        entries[3].reference(),
        HostValue::Float(f64::NAN),
    );
    expect_code(
        engine.apply_update(&non_finite_delta),
        RuntimeErrorCode::ProjectionInvalid,
        "non-finite delta",
    );
    assert_eq!(engine.snapshot(), after_three);

    expect_code(
        ProjectionEngine::new(
            Arc::clone(&service),
            spec,
            instance_id,
            alpha,
            Arc::new(OversizedInitialReducer),
            projection_limits,
        ),
        RuntimeErrorCode::ProjectionInvalid,
        "oversized initial state",
    );
}

#[test]
fn projection_reducer_failures_leave_snapshot_and_history_unchanged() {
    let service = Arc::new(EventLogService::in_memory());
    let instance_id = instance(7);
    let alpha = stream("reducer-failure");
    let entries = [
        append(&service, &instance_id, &alpha, message("one")),
        append(&service, &instance_id, &alpha, message("two")),
    ];
    let spec = transcript_spec();
    let engine = expect_ok(
        ProjectionEngine::new(
            Arc::clone(&service),
            spec.clone(),
            instance_id.clone(),
            alpha.clone(),
            Arc::new(RejectingReducer),
            ProjectionLimits::default(),
        ),
        "rejecting engine",
    );
    let before = engine.snapshot();
    expect_code(
        engine.rebuild(),
        RuntimeErrorCode::ProjectionInvalid,
        "rebuild reducer failure",
    );
    assert_eq!(engine.snapshot(), before);
    let update = update_for(spec.id(), &entries[0]);
    expect_code(
        engine.apply_update(&update),
        RuntimeErrorCode::ProjectionInvalid,
        "delta reducer failure",
    );
    assert_eq!(engine.snapshot(), before);
}

#[test]
fn projection_restore_replays_entries_after_checkpoint_and_rejects_invalid_cursors() {
    let service = Arc::new(EventLogService::in_memory());
    let instance_id = instance(8);
    let alpha = stream("restore");
    let entries = [
        append(&service, &instance_id, &alpha, message("one")),
        append(
            &service,
            &instance_id,
            &alpha,
            tool_call("call-1", "search"),
        ),
        append(&service, &instance_id, &alpha, user_input("three")),
        append(&service, &instance_id, &alpha, message("four")),
    ];
    let spec = transcript_spec();
    let full_engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let full = expect_ok(full_engine.rebuild(), "full reference rebuild");

    let checkpoint_engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    expect_ok(
        checkpoint_engine.apply_update(&update_for(spec.id(), &entries[0])),
        "checkpoint first",
    );
    expect_ok(
        checkpoint_engine.apply_update(&update_for(spec.id(), &entries[1])),
        "checkpoint second",
    );
    let checkpoint = checkpoint_engine.snapshot();
    assert_eq!(checkpoint.revision(), ProjectionRevision::new(2));
    assert_eq!(checkpoint.cursor().last_sequence(), Some(sequence(2)));

    let restored_engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let restored = expect_ok(restored_engine.restore(&checkpoint), "restore checkpoint");
    assert_eq!(restored.state(), full.state());
    assert_eq!(restored.cursor(), full.cursor());
    assert_eq!(restored.revision(), ProjectionRevision::new(3));
    assert_eq!(restored_engine.snapshot(), restored);
    assert_eq!(full_engine.snapshot(), full);

    let empty_checkpoint = ProjectionSnapshot::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::start(alpha.clone()),
            ProjectionRevision::INITIAL,
        ),
        HostValue::Array(Vec::new()),
    );
    let empty_restore_engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let restored_from_empty = expect_ok(
        empty_restore_engine.restore(&empty_checkpoint),
        "restore from empty state",
    );
    assert_eq!(restored_from_empty.state(), full.state());
    assert_eq!(restored_from_empty.cursor(), full.cursor());
    assert_eq!(restored_from_empty.revision(), ProjectionRevision::new(1));

    let engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let before = engine.snapshot();
    let ahead = ProjectionSnapshot::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::after(alpha.clone(), sequence(9)),
            ProjectionRevision::new(2),
        ),
        HostValue::Array(Vec::new()),
    );
    expect_code(
        engine.restore(&ahead),
        RuntimeErrorCode::ProjectionCursorInvalid,
        "checkpoint cursor past durable stream",
    );
    assert_eq!(engine.snapshot(), before);
    let wrong_stream = ProjectionSnapshot::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::start(stream("other")),
            ProjectionRevision::new(2),
        ),
        HostValue::Array(Vec::new()),
    );
    expect_code(
        engine.restore(&wrong_stream),
        RuntimeErrorCode::ProjectionCursorInvalid,
        "checkpoint cursor on foreign stream",
    );
    let foreign_projection = ProjectionSnapshot::new(
        projection("test.other"),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::start(alpha.clone()),
            ProjectionRevision::new(0),
        ),
        HostValue::Array(Vec::new()),
    );
    expect_code(
        engine.restore(&foreign_projection),
        RuntimeErrorCode::ProjectionInvalid,
        "checkpoint snapshot from foreign projection",
    );
    let foreign_instance = ProjectionSnapshot::new(
        spec.id().clone(),
        instance(99),
        ProjectionCheckpoint::new(
            ProjectionCursor::start(alpha.clone()),
            ProjectionRevision::new(0),
        ),
        HostValue::Array(Vec::new()),
    );
    expect_code(
        engine.restore(&foreign_instance),
        RuntimeErrorCode::ProjectionInvalid,
        "checkpoint snapshot from foreign instance",
    );

    let empty_service = Arc::new(EventLogService::in_memory());
    let exhausted_engine = transcript_engine(
        empty_service,
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let exhausted = ProjectionSnapshot::new(
        spec.id().clone(),
        instance_id,
        ProjectionCheckpoint::new(
            ProjectionCursor::start(alpha),
            ProjectionRevision::new(u64::MAX),
        ),
        HostValue::Array(Vec::new()),
    );
    expect_code(
        exhausted_engine.restore(&exhausted),
        RuntimeErrorCode::ProjectionInvalid,
        "exhausted revision space",
    );
}

#[test]
fn projection_reconnect_resumes_retained_history_or_rebuilds_from_log() {
    let service = Arc::new(EventLogService::in_memory());
    let instance_id = instance(9);
    let alpha = stream("reconnect");
    let entries = vec![
        append(&service, &instance_id, &alpha, message("one")),
        append(&service, &instance_id, &alpha, message("two")),
        append(&service, &instance_id, &alpha, message("three")),
    ];
    let spec = transcript_spec();
    let limits = expect_ok(
        ProjectionLimits::new(ValueLimits::default(), 8, 2),
        "small history limits",
    );
    let engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        limits,
    );
    for entry in &entries {
        expect_ok(
            engine.apply_update(&update_for(spec.id(), entry)),
            "apply live update",
        );
    }
    let current = engine.snapshot();
    assert_eq!(current.revision(), ProjectionRevision::new(3));

    let resume_from_one = ProjectionReconnectRequest::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::after(alpha.clone(), sequence(1)),
            ProjectionRevision::new(1),
        ),
    );
    let resumed = expect_ok(
        engine.reconnect(&resume_from_one),
        "resume from retained history",
    );
    assert_eq!(resumed.outcome(), ProjectionReconnectOutcome::Resume);
    assert_eq!(resumed.snapshot(), &current);
    assert_eq!(resumed.updates().len(), 2);
    assert_eq!(resumed.updates()[0].sequence(), sequence(2));
    assert_eq!(resumed.updates()[1].sequence(), sequence(3));

    let resume_from_two = ProjectionReconnectRequest::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::after(alpha.clone(), sequence(2)),
            ProjectionRevision::new(2),
        ),
    );
    let resumed_one = expect_ok(engine.reconnect(&resume_from_two), "resume one delta");
    assert_eq!(resumed_one.outcome(), ProjectionReconnectOutcome::Resume);
    assert_eq!(resumed_one.updates().len(), 1);
    assert_eq!(resumed_one.updates()[0].sequence(), sequence(3));
    assert_eq!(resumed_one.snapshot(), &current);

    let resume_current = ProjectionReconnectRequest::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::after(alpha.clone(), sequence(3)),
            ProjectionRevision::new(3),
        ),
    );
    let up_to_date = expect_ok(engine.reconnect(&resume_current), "resume current");
    assert_eq!(up_to_date.outcome(), ProjectionReconnectOutcome::Resume);
    assert!(up_to_date.updates().is_empty());
    assert_eq!(up_to_date.snapshot(), &current);

    let expired_history = ProjectionReconnectRequest::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::start(alpha.clone()),
            ProjectionRevision::INITIAL,
        ),
    );
    let rebuilt = expect_ok(engine.reconnect(&expired_history), "expired cursor rebuild");
    assert_eq!(
        rebuilt.outcome(),
        ProjectionReconnectOutcome::RebuildFromLog
    );
    assert!(rebuilt.updates().is_empty());
    assert_eq!(rebuilt.snapshot().state(), current.state());
    assert_eq!(rebuilt.snapshot().cursor(), current.cursor());
    assert_eq!(rebuilt.snapshot().revision(), ProjectionRevision::new(4));
    assert_eq!(engine.snapshot(), *rebuilt.snapshot());

    let stale_lineage = ProjectionReconnectRequest::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::after(alpha.clone(), sequence(2)),
            ProjectionRevision::new(3),
        ),
    );
    let rebuilt_again = expect_ok(engine.reconnect(&stale_lineage), "stale revision rebuild");
    assert_eq!(
        rebuilt_again.outcome(),
        ProjectionReconnectOutcome::RebuildFromLog
    );
    assert_eq!(
        rebuilt_again.snapshot().revision(),
        ProjectionRevision::new(5)
    );

    let wrong_stream = ProjectionReconnectRequest::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::after(stream("other"), sequence(1)),
            ProjectionRevision::new(5),
        ),
    );
    expect_code(
        engine.reconnect(&wrong_stream),
        RuntimeErrorCode::ProjectionCursorInvalid,
        "reconnect cursor on foreign stream",
    );
    let ahead = ProjectionReconnectRequest::new(
        spec.id().clone(),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::after(alpha.clone(), sequence(9)),
            ProjectionRevision::new(5),
        ),
    );
    expect_code(
        engine.reconnect(&ahead),
        RuntimeErrorCode::ProjectionCursorInvalid,
        "reconnect cursor past durable stream",
    );
    let foreign_projection = ProjectionReconnectRequest::new(
        projection("test.other"),
        instance_id.clone(),
        ProjectionCheckpoint::new(
            ProjectionCursor::after(alpha.clone(), sequence(3)),
            ProjectionRevision::new(5),
        ),
    );
    expect_code(
        engine.reconnect(&foreign_projection),
        RuntimeErrorCode::ProjectionInvalid,
        "reconnect for foreign projection",
    );
    let foreign_instance = ProjectionReconnectRequest::new(
        spec.id().clone(),
        instance(99),
        ProjectionCheckpoint::new(
            ProjectionCursor::after(alpha, sequence(3)),
            ProjectionRevision::new(5),
        ),
    );
    expect_code(
        engine.reconnect(&foreign_instance),
        RuntimeErrorCode::ProjectionInvalid,
        "reconnect for foreign instance",
    );
}

#[test]
fn projection_rebuild_and_engines_are_stream_scoped_with_bounded_read_pages() {
    let log_limits = expect_ok(
        EventLogLimits::new(ValueLimits::default(), 16, 4, 2, 32),
        "log page limit",
    );
    let service = Arc::new(expect_ok(
        EventLogService::in_memory_with_limits(log_limits),
        "paged service",
    ));
    let instance_id = instance(10);
    let alpha = stream("alpha");
    let beta = stream("beta");
    let mut alpha_entries = Vec::new();
    let mut beta_entries = Vec::new();
    for index in 1..=5u64 {
        alpha_entries.push(append(
            &service,
            &instance_id,
            &alpha,
            message(&format!("alpha-{index}")),
        ));
        if index <= 2 {
            beta_entries.push(append(
                &service,
                &instance_id,
                &beta,
                user_input(&format!("beta-{index}")),
            ));
        }
    }
    expect_code(
        service.read_events(&instance_id, &alpha, None, 3),
        RuntimeErrorCode::InvalidArgument,
        "service read beyond its configured page limit",
    );
    let limits = expect_ok(
        ProjectionLimits::new(ValueLimits::default(), 8, 4),
        "projection page limits",
    );
    let spec = transcript_spec();
    let alpha_engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        limits,
    );
    let alpha_snapshot = expect_ok(alpha_engine.rebuild(), "paged alpha rebuild");
    assert_eq!(
        alpha_snapshot.cursor(),
        &ProjectionCursor::after(alpha.clone(), sequence(5))
    );
    assert_eq!(
        alpha_snapshot.state(),
        &HostValue::Array(
            alpha_entries
                .iter()
                .map(|entry| expect_ok(event_item(entry), "alpha item"))
                .collect()
        )
    );

    let beta_engine = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &beta,
        spec.clone(),
        limits,
    );
    let beta_snapshot = expect_ok(beta_engine.rebuild(), "paged beta rebuild");
    assert_eq!(
        beta_snapshot.cursor(),
        &ProjectionCursor::after(beta.clone(), sequence(2))
    );
    assert_eq!(
        beta_snapshot.state(),
        &HostValue::Array(
            beta_entries
                .iter()
                .map(|entry| expect_ok(event_item(entry), "beta item"))
                .collect()
        )
    );
    assert_eq!(alpha_engine.snapshot(), alpha_snapshot);
    assert_eq!(beta_engine.snapshot(), beta_snapshot);
    assert_eq!(read_all(&service, &instance_id, &alpha), alpha_entries);
    assert_eq!(read_all(&service, &instance_id, &beta), beta_entries);
}

#[test]
fn projection_rebuild_and_restore_recover_after_event_log_reopen_without_rewriting_log() {
    let temp = TempRoot::new("reopen");
    let service = Arc::new(expect_ok(
        EventLogService::open_file(temp.path(), EventLogLimits::default()),
        "open file-backed service",
    ));
    let instance_id = instance(11);
    let alpha = stream("durable");
    let beta = stream("noise");
    let entries = vec![
        append(&service, &instance_id, &alpha, message("one")),
        append(
            &service,
            &instance_id,
            &alpha,
            tool_call("call-1", "search"),
        ),
        append(&service, &instance_id, &alpha, user_input("three")),
    ];
    append(&service, &instance_id, &beta, message("other stream"));
    let spec = transcript_spec();

    let incremental = transcript_engine(
        Arc::clone(&service),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    for entry in &entries {
        expect_ok(
            incremental.apply_update(&update_for(spec.id(), entry)),
            "incremental update before reopen",
        );
    }
    let incremental_snapshot = incremental.snapshot();
    let log_file = temp.path().join("eventlog.v1.jsonl");
    let log_before = expect_ok(fs::read(&log_file), "read event log file before reopen");
    drop(incremental);
    drop(service);

    let reopened = Arc::new(expect_ok(
        EventLogService::open_file(temp.path(), EventLogLimits::default()),
        "reopen file-backed service",
    ));
    let rebuilt_engine = transcript_engine(
        Arc::clone(&reopened),
        &instance_id,
        &alpha,
        spec.clone(),
        ProjectionLimits::default(),
    );
    let rebuilt = expect_ok(rebuilt_engine.rebuild(), "rebuild after reopen");
    assert_eq!(rebuilt.state(), incremental_snapshot.state());
    assert_eq!(rebuilt.cursor(), incremental_snapshot.cursor());
    assert_eq!(rebuilt.revision(), ProjectionRevision::new(1));

    let restored_engine = transcript_engine(
        Arc::clone(&reopened),
        &instance_id,
        &alpha,
        spec,
        ProjectionLimits::default(),
    );
    let restored = expect_ok(
        restored_engine.restore(&incremental_snapshot),
        "restore retained checkpoint after reopen",
    );
    assert_eq!(restored.state(), incremental_snapshot.state());
    assert_eq!(restored.cursor(), incremental_snapshot.cursor());
    assert_eq!(
        restored.revision(),
        ProjectionRevision::new(incremental_snapshot.revision().value() + 1)
    );

    let log_after = expect_ok(fs::read(&log_file), "read event log file after");
    assert_eq!(log_before, log_after);
    assert_eq!(read_all(&reopened, &instance_id, &alpha), entries);
}

#[test]
fn projection_spec_and_log_reject_transient_token_delta_facts() {
    let spec = transcript_spec();
    let spellings: Vec<&str> = spec
        .accepted_kinds()
        .iter()
        .map(|kind| kind.as_str())
        .collect();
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
    for forbidden in ["token_delta", "delta", "chunk", "progress"] {
        assert!(
            !spellings.contains(&forbidden),
            "projection must never accept transient `{forbidden}` as a durable kind"
        );
    }

    let instance_id = instance(12);
    let codec = EventLogJsonCodec::new();
    let transient = format!(
        "{{\"version\":\"eventlog/v1\",\"event_id\":1,\"instance_id\":\"{instance_id}\",\"stream_id\":\"alpha\",\"sequence\":1,\"kind\":\"token_delta\",\"payload\":null}}"
    );
    expect_code(
        codec.decode(&transient),
        RuntimeErrorCode::EventLogInvalid,
        "transient token delta record",
    );
}
