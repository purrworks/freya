//! Runtime persistence hooks that record steer, run and tool facts in the
//! durable `eventlog/v1` service.
//!
//! The runtime owns two deterministic durable stream conventions per app
//! instance:
//!
//! - **`run:<run_id>`** for one run's semantic facts: its `run_status_change`
//!   transitions, accepted steer `user_input` facts and the `tool_call` /
//!   `tool_result` facts of tools invoked in that run's [`CallContext`]. The
//!   stream identity is derived only from the runtime-allocated [`RunId`], so
//!   two runs of the same instance or of different instances never share
//!   ordering state and all facts of one run can be replayed in order.
//! - **`instance:tools`** for tool facts invoked outside any run, such as
//!   [`RuntimeHandle::invoke_tool`]. Each app instance owns its own copy of
//!   that stream identity, so instance isolation is preserved by the
//!   `(AppInstanceId, EventStreamId)` key.
//! - **`job:<n>`** for one background job's semantic lifecycle transitions.
//!   The stream identity is the opaque [`JobId`](crate::JobId) spelling, so
//!   jobs of one instance and across instances never share ordering state and
//!   each job's accepted submission and state transitions replay in order.
//! - **`instance:packages`** for committed package reload facts of one app
//!   instance. Each successful host reload appends one `workflow_transition`
//!   fact whose bounded source and target labels are the replaced and
//!   committed package versions and whose payload carries the plugin identity,
//!   package role (`app` or `plugin`) and the replaced and committed activation
//!   generations. A failed reload appends nothing.
//!
//! The [`EventLogService`] remains the only owner of per-stream
//! [`EventSequence`](crate::EventSequence) assignment and global
//! [`LogEventId`](crate::LogEventId) allocation; the hooks here never assign
//! ordering or identity and never produce token deltas, output chunks or
//! transient [`RunEvent`](crate::RunEvent) values.
//!
//! # Tool call identity and payload envelopes
//!
//! Every executed guarded tool call receives one runtime-generated bounded
//! call identity of the form `tool-call-<n>` from a process-wide monotonic
//! counter. The same identity is written on the `tool_call` entry and on the
//! matching `tool_result` entry, so projections correlate the pair without
//! interpreting arguments or results. Durable entry sequence and event
//! identity stay authoritative across runtime restarts.
//!
//! A recorded tool result uses a runtime-defined bounded envelope payload:
//!
//! - success: `{ "ok": true, "value": <tool result> }`
//! - failure: `{ "ok": false, "code": "<stable tool failure code>", "message": "<message>" }`
//!
//! A recorded steer `user_input` payload is the bounded steer input value
//! itself. The runtime never interprets app-facing payload shape further; the
//! service enforces the configured value limits fail-closed.
//!
//! [`CallContext`]: crate::CallContext
//! [`RuntimeHandle::invoke_tool`]: crate::RuntimeHandle::invoke_tool

use std::sync::atomic::{AtomicU64, Ordering};

use freya_kernel::Generation;
use freya_lua_host::HostValue;

use crate::error::RuntimeError;
use crate::identity::{AppInstanceId, RunId};
use crate::jobs::JobId;
use crate::run_protocol::RunState;

use super::event::{
    EventLogEntry, EventLogKind, RunStatusChangeEvent, ToolCallEvent, ToolResultEvent,
    UserInputEvent, WorkflowTransitionEvent,
};
use super::identity::EventStreamId;
use super::service::EventLogService;

/// Prefix of the runtime-owned per-run durable stream identity.
pub(crate) const RUN_STREAM_PREFIX: &str = "run:";

/// Stream identity of runtime-recorded tool facts that are not bound to a run.
pub(crate) const INSTANCE_TOOL_STREAM: &str = "instance:tools";

/// Stream identity of runtime-recorded package reload facts for one instance.
pub(crate) const INSTANCE_PACKAGE_STREAM: &str = "instance:packages";

/// Process-wide monotonic counter for generated tool call identities.
static NEXT_TOOL_CALL: AtomicU64 = AtomicU64::new(1);

/// Returns the runtime-owned durable event stream identity for one run.
pub(crate) fn run_event_stream(run_id: &str) -> Result<EventStreamId, RuntimeError> {
    EventStreamId::new(format!("{RUN_STREAM_PREFIX}{run_id}"))
}

/// Returns the runtime-owned durable event stream identity used for tool facts
/// invoked outside any run.
pub(crate) fn tool_event_stream() -> Result<EventStreamId, RuntimeError> {
    EventStreamId::new(INSTANCE_TOOL_STREAM)
}

/// Returns the runtime-owned durable event stream identity used for committed
/// package reload facts of one app instance.
pub(crate) fn package_event_stream() -> Result<EventStreamId, RuntimeError> {
    EventStreamId::new(INSTANCE_PACKAGE_STREAM)
}

/// The bounded payload identity of one committed package reload fact.
pub(crate) struct PackageReloadFact<'a> {
    pub(crate) plugin: &'a str,
    pub(crate) role: &'a str,
    pub(crate) previous_version: &'a str,
    pub(crate) version: &'a str,
    pub(crate) previous_generation: Generation,
    pub(crate) generation: Generation,
}

/// Appends one committed package reload fact to the instance package stream.
///
/// The closed `eventlog/v1` `workflow_transition` kind carries the replaced and
/// committed package versions as its bounded source and target state labels.
/// The payload is a bounded runtime-defined envelope with the plugin identity,
/// package role (`app` or `plugin`) and the replaced and committed activation
/// generations. A failed load never appends a fact.
pub(crate) fn append_package_reload(
    event_log: &EventLogService,
    instance: &AppInstanceId,
    fact: PackageReloadFact<'_>,
) -> Result<EventLogEntry, RuntimeError> {
    let stream = package_event_stream()?;
    let payload = HostValue::map([
        (
            "plugin".to_owned(),
            HostValue::String(fact.plugin.to_owned()),
        ),
        ("role".to_owned(), HostValue::String(fact.role.to_owned())),
        (
            "previous_generation".to_owned(),
            HostValue::String(fact.previous_generation.to_string()),
        ),
        (
            "generation".to_owned(),
            HostValue::String(fact.generation.to_string()),
        ),
    ]);
    let kind = EventLogKind::WorkflowTransition(WorkflowTransitionEvent::new(
        fact.previous_version.to_owned(),
        fact.version.to_owned(),
        payload,
    )?);
    event_log.append(instance, &stream, kind)
}

/// Selects the durable stream for one tool call: the run stream when the call
/// context names a run, otherwise the instance tool stream.
pub(crate) fn tool_fact_stream(run_id: Option<&str>) -> Result<EventStreamId, RuntimeError> {
    match run_id {
        Some(run_id) => run_event_stream(run_id),
        None => tool_event_stream(),
    }
}

/// Generates the next process-wide tool call correlation identity.
pub(crate) fn next_tool_call_id() -> String {
    let sequence = NEXT_TOOL_CALL.fetch_add(1, Ordering::Relaxed);
    format!("tool-call-{sequence}")
}

/// Builds a durable run status change fact.
pub(crate) fn run_status_kind(run: &RunId, state: RunState) -> EventLogKind {
    EventLogKind::RunStatusChange(RunStatusChangeEvent::new(run.clone(), state))
}

/// Builds a durable steer input fact carrying the bounded input value.
pub(crate) fn user_input_kind(input: HostValue) -> EventLogKind {
    EventLogKind::UserInput(UserInputEvent::new(input))
}

/// Builds a durable tool call fact for one generated call identity.
pub(crate) fn tool_call_kind(
    call_id: &str,
    tool: &str,
    arguments: HostValue,
) -> Result<EventLogKind, RuntimeError> {
    Ok(EventLogKind::ToolCall(ToolCallEvent::new(
        call_id.to_owned(),
        tool.to_owned(),
        arguments,
    )?))
}

/// Wraps one successful tool execution result in the runtime result envelope.
pub(crate) fn tool_success_payload(value: HostValue) -> HostValue {
    HostValue::map([
        ("ok".to_owned(), HostValue::Bool(true)),
        ("value".to_owned(), value),
    ])
}

/// Wraps one structured tool execution failure in the runtime result envelope.
pub(crate) fn tool_failure_payload(code: &str, message: &str) -> HostValue {
    HostValue::map([
        ("ok".to_owned(), HostValue::Bool(false)),
        ("code".to_owned(), HostValue::String(code.to_owned())),
        ("message".to_owned(), HostValue::String(message.to_owned())),
    ])
}

/// Builds a durable tool result fact in the runtime result envelope.
pub(crate) fn tool_result_kind(
    call_id: &str,
    payload: HostValue,
) -> Result<EventLogKind, RuntimeError> {
    Ok(EventLogKind::ToolResult(ToolResultEvent::new(
        call_id.to_owned(),
        payload,
    )?))
}

/// Returns the runtime-owned durable event stream identity of one job.
pub(crate) fn job_event_stream(job: &JobId) -> Result<EventStreamId, RuntimeError> {
    EventStreamId::new(job.to_string())
}

/// Builds one durable job lifecycle transition fact.
///
/// Job state machine facts use the closed `eventlog/v1` `workflow_transition`
/// kind with closed `job/v1` state spellings as the bounded from/to labels and
/// a bounded runtime-defined payload envelope documented in the [`jobs`]
/// module. No core `eventlog/v1` kind is added for jobs.
///
/// [`jobs`]: crate::jobs
pub(crate) fn job_transition_kind(
    from: &str,
    to: &str,
    payload: HostValue,
) -> Result<EventLogKind, RuntimeError> {
    Ok(EventLogKind::WorkflowTransition(
        WorkflowTransitionEvent::new(from.to_owned(), to.to_owned(), payload)?,
    ))
}

/// Appends one durable job lifecycle transition fact to the job's stream.
pub(crate) fn append_job_transition(
    event_log: &EventLogService,
    instance: &AppInstanceId,
    job: &JobId,
    from: &str,
    to: &str,
    payload: HostValue,
) -> Result<EventLogEntry, RuntimeError> {
    let stream = job_event_stream(job)?;
    let kind = job_transition_kind(from, to, payload)?;
    event_log.append(instance, &stream, kind)
}

/// Appends one `run_status_change` fact to the run's durable stream.
pub(crate) fn append_run_status(
    event_log: &EventLogService,
    instance: &AppInstanceId,
    run: &RunId,
    state: RunState,
) -> Result<EventLogEntry, RuntimeError> {
    let stream = run_event_stream(run.as_str())?;
    event_log.append(instance, &stream, run_status_kind(run, state))
}

/// Appends one accepted steer input as a `user_input` fact on the run stream.
pub(crate) fn append_user_input(
    event_log: &EventLogService,
    instance: &AppInstanceId,
    run: &RunId,
    input: HostValue,
) -> Result<EventLogEntry, RuntimeError> {
    let stream = run_event_stream(run.as_str())?;
    event_log.append(instance, &stream, user_input_kind(input))
}

/// Appends one `tool_call` fact for an authorized call about to execute and
/// returns the generated call identity.
pub(crate) fn append_tool_call(
    event_log: &EventLogService,
    instance: &AppInstanceId,
    run_id: Option<&str>,
    tool: &str,
    arguments: HostValue,
) -> Result<String, RuntimeError> {
    let stream = tool_fact_stream(run_id)?;
    let call_id = next_tool_call_id();
    let kind = tool_call_kind(&call_id, tool, arguments)?;
    let _entry = event_log.append(instance, &stream, kind)?;
    Ok(call_id)
}

/// Appends the `tool_result` fact matching one previously recorded call.
pub(crate) fn append_tool_result(
    event_log: &EventLogService,
    instance: &AppInstanceId,
    run_id: Option<&str>,
    call_id: &str,
    payload: HostValue,
) -> Result<EventLogEntry, RuntimeError> {
    let stream = tool_fact_stream(run_id)?;
    let kind = tool_result_kind(call_id, payload)?;
    event_log.append(instance, &stream, kind)
}
