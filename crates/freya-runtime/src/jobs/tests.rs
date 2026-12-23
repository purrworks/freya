//! Unit tests for the generic job protocol, coordinator and durable facts.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use freya_kernel::{Generation, KernelName, PluginId, Scope};
use freya_lua_host::{HostValue, ValueLimits};

use super::protocol::{validate_job_value, JobFailure, JobId, JobSpec, JobState};
use super::{
    JobCoordinator, JobExecutionOutcome, JobLimits, JobRecord, JobWaitStart, JobWork, JobWorkFuture,
};
use crate::durable::{EventLogKind, EventLogLimits, EventLogService, EventStreamId};
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;

const TEST_APP: &str = "lua.jobs.test";

fn test_instance(sequence: u64) -> AppInstanceId {
    AppInstanceId::from_name(KernelName::from_string(format!(
        "freya.instance.jobs.{sequence}"
    )))
}

fn test_scope() -> freya_kernel::ScopeId {
    Scope::new_root().id()
}

fn test_plugin(name: &str) -> PluginId {
    PluginId::from_string(name.to_owned())
}

fn test_coordinator_with(
    limits: JobLimits,
    value_limits: ValueLimits,
    event_log: Arc<EventLogService>,
) -> Arc<JobCoordinator> {
    Arc::new(JobCoordinator::new(
        test_instance(1),
        KernelName::from_string(TEST_APP.to_owned()),
        test_scope(),
        limits,
        value_limits,
        event_log,
    ))
}

fn test_coordinator(limits: JobLimits) -> (Arc<JobCoordinator>, Arc<EventLogService>) {
    let event_log = Arc::new(EventLogService::in_memory());
    let coordinator = test_coordinator_with(limits, ValueLimits::default(), Arc::clone(&event_log));
    (coordinator, event_log)
}

fn job_noop_work() -> JobWork {
    Box::new(|_context, _input| Box::pin(async { Ok(HostValue::Null) }) as JobWorkFuture)
}

fn spec(label: &str) -> JobSpec {
    match JobSpec::new(label, HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("the test job spec must be valid: {error}"),
    }
}

fn submit(
    coordinator: &Arc<JobCoordinator>,
    plugin: &PluginId,
    generation: Generation,
    label: &str,
) -> (JobId, super::JobHandle) {
    match coordinator.submit(plugin.clone(), generation, spec(label), job_noop_work()) {
        Ok((receipt, handle)) => (receipt.job_id(), handle),
        Err(error) => panic!("the test job submission must be accepted: {error}"),
    }
}

fn expect_code<T: std::fmt::Debug>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
    label: &str,
) -> RuntimeError {
    match result {
        Ok(value) => panic!("{label}: expected {code}, got {value:?}"),
        Err(error) => {
            assert_eq!(error.code(), code, "{label}: unexpected error code");
            assert!(!error.message().is_empty(), "{label}: empty message");
            error
        }
    }
}

fn durable_transitions(
    event_log: &EventLogService,
    instance: &AppInstanceId,
    job: JobId,
) -> Vec<(String, String, HostValue)> {
    let stream = match EventStreamId::new(job.to_string()) {
        Ok(stream) => stream,
        Err(error) => panic!("the job stream id must be valid: {error}"),
    };
    let entries = match event_log.read_events(instance, &stream, None, 8) {
        Ok(entries) => entries,
        Err(error) => panic!("reading the job stream failed: {error}"),
    };
    entries
        .into_iter()
        .map(|entry| match entry.kind() {
            EventLogKind::WorkflowTransition(transition) => (
                transition.from().to_owned(),
                transition.to().to_owned(),
                transition.payload().clone(),
            ),
            other => panic!("expected a workflow transition job fact, got {other:?}"),
        })
        .collect()
}

#[test]
fn queued_jobs_respect_capacity_concurrency_and_record_ordered_durable_facts() {
    let limits = match JobLimits::new(2, 1, 4) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let (coordinator, event_log) = test_coordinator(limits);
    let plugin = test_plugin("plugin.one");
    let generation = Generation::allocate();

    let (first_id, _first_handle) = submit(&coordinator, &plugin, generation, "first");
    let (second_id, _second_handle) = submit(&coordinator, &plugin, generation, "second");
    let rejected = expect_code(
        coordinator.submit(plugin.clone(), generation, spec("third"), job_noop_work()),
        RuntimeErrorCode::JobFull,
        "over-capacity submission",
    );
    assert!(rejected.message().contains("capacity"));

    let transitions = durable_transitions(&event_log, &test_instance(1), first_id);
    assert_eq!(transitions.len(), 1);
    assert_eq!(transitions[0].0, "none");
    assert_eq!(transitions[0].1, "queued");
    assert_eq!(
        transitions[0].2.get("protocol"),
        Some(&HostValue::String("job/v1".to_owned()))
    );
    assert_eq!(
        transitions[0].2.get("job_id"),
        Some(&HostValue::String(first_id.to_string()))
    );
    assert_eq!(
        transitions[0].2.get("state"),
        Some(&HostValue::String("queued".to_owned()))
    );

    let started = coordinator.start_ready();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].job_id, first_id);
    let running = match coordinator.record_host(first_id) {
        Ok(record) => record,
        Err(error) => panic!("reading the running job failed: {error}"),
    };
    assert_eq!(running.state(), JobState::Running);
    assert_eq!(
        match coordinator.record_host(second_id) {
            Ok(record) => record.state(),
            Err(error) => panic!("reading the queued job failed: {error}"),
        },
        JobState::Queued
    );

    coordinator.finish(
        first_id,
        JobExecutionOutcome::Succeeded(HostValue::String("done".to_owned())),
    );
    let first_record = match coordinator.record_host(first_id) {
        Ok(record) => record,
        Err(error) => panic!("reading the terminal job failed: {error}"),
    };
    assert_eq!(first_record.state(), JobState::Succeeded);
    assert_eq!(
        first_record.result(),
        Some(&HostValue::String("done".to_owned()))
    );
    assert!(first_record.failure().is_none());

    let started = coordinator.start_ready();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].job_id, second_id);
    coordinator.finish(
        second_id,
        JobExecutionOutcome::Failed(JobFailure::bounded("CALLBACK_FAILED", "boom")),
    );
    let second_record = match coordinator.record_host(second_id) {
        Ok(record) => record,
        Err(error) => panic!("reading the failed job failed: {error}"),
    };
    assert_eq!(second_record.state(), JobState::Failed);
    assert_eq!(
        second_record.failure().map(JobFailure::code),
        Some("CALLBACK_FAILED")
    );

    let first_transitions = durable_transitions(&event_log, &test_instance(1), first_id);
    let states: Vec<(&str, &str)> = first_transitions
        .iter()
        .map(|(from, to, _)| (from.as_str(), to.as_str()))
        .collect();
    assert_eq!(
        states,
        [
            ("none", "queued"),
            ("queued", "running"),
            ("running", "succeeded")
        ]
    );
    assert_eq!(
        first_transitions[2].2.get("result"),
        Some(&HostValue::String("done".to_owned()))
    );
    let second_transitions = durable_transitions(&event_log, &test_instance(1), second_id);
    let states: Vec<(&str, &str)> = second_transitions
        .iter()
        .map(|(from, to, _)| (from.as_str(), to.as_str()))
        .collect();
    assert_eq!(
        states,
        [
            ("none", "queued"),
            ("queued", "running"),
            ("running", "failed")
        ]
    );
    let error = first_error_payload(&second_transitions[2].2);
    assert_eq!(
        error.get("code"),
        Some(&HostValue::String("CALLBACK_FAILED".to_owned()))
    );
}

fn first_error_payload(payload: &HostValue) -> &HostValue {
    match payload.get("error") {
        Some(error) => error,
        None => panic!("the failed transition payload has no error envelope"),
    }
}

#[test]
fn queued_cancellation_never_runs_work_and_settles_the_waiter_once() {
    let limits = match JobLimits::new(4, 1, 4) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let (coordinator, event_log) = test_coordinator(limits);
    let plugin = test_plugin("plugin.cancel");
    let generation = Generation::allocate();
    let called = Arc::new(AtomicUsize::new(0));
    let work_called = Arc::clone(&called);
    let (receipt, handle) = match coordinator.submit(
        plugin.clone(),
        generation,
        spec("queued-cancel"),
        Box::new(move |_context, _input| {
            let _previous = work_called.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(HostValue::Null) }) as JobWorkFuture
        }),
    ) {
        Ok(pair) => pair,
        Err(error) => panic!("submission failed: {error}"),
    };
    let job_id = receipt.job_id();
    assert!(coordinator.cancel_host(job_id).is_ok_and(|changed| changed));
    assert_eq!(
        coordinator
            .record_host(job_id)
            .map(|record| record.state())
            .ok(),
        Some(JobState::Cancelled)
    );
    assert_eq!(called.load(Ordering::Relaxed), 0);
    assert!(coordinator.start_ready().is_empty());
    assert_eq!(called.load(Ordering::Relaxed), 0);
    assert!(coordinator
        .cancel_host(job_id)
        .is_ok_and(|changed| !changed));
    let transitions = durable_transitions(&event_log, &test_instance(1), job_id);
    let states: Vec<(&str, &str)> = transitions
        .iter()
        .map(|(from, to, _)| (from.as_str(), to.as_str()))
        .collect();
    assert_eq!(states, [("none", "queued"), ("queued", "cancelled")]);

    let error = expect_code(
        futures_block_on(handle.wait()),
        RuntimeErrorCode::JobCancelled,
        "queued cancellation waiter",
    );
    assert!(error.message().contains("cancelled"));
}

#[test]
fn running_cancellation_transitions_through_cancelling_and_is_idempotent() {
    let limits = match JobLimits::new(4, 1, 4) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let (coordinator, event_log) = test_coordinator(limits);
    let plugin = test_plugin("plugin.running");
    let generation = Generation::allocate();
    let (job_id, handle) = submit(&coordinator, &plugin, generation, "running-cancel");
    let started = coordinator.start_ready();
    assert_eq!(started.len(), 1);
    let cancellation = started[0].context.cancellation().clone();
    assert!(!cancellation.is_cancelled());

    assert!(coordinator.cancel_host(job_id).is_ok_and(|changed| changed));
    assert!(cancellation.is_cancelled());
    assert_eq!(
        coordinator.record_host(job_id).map(|record| record.state()),
        Ok(JobState::Cancelling)
    );
    assert!(coordinator
        .cancel_host(job_id)
        .is_ok_and(|changed| !changed));
    coordinator.finish(job_id, JobExecutionOutcome::Cancelled);
    assert_eq!(
        coordinator.record_host(job_id).map(|record| record.state()),
        Ok(JobState::Cancelled)
    );
    let transitions = durable_transitions(&event_log, &test_instance(1), job_id);
    let states: Vec<(&str, &str)> = transitions
        .iter()
        .map(|(from, to, _)| (from.as_str(), to.as_str()))
        .collect();
    assert_eq!(
        states,
        [
            ("none", "queued"),
            ("queued", "running"),
            ("running", "cancelling"),
            ("cancelling", "cancelled")
        ]
    );
    let error = expect_code(
        futures_block_on(handle.wait()),
        RuntimeErrorCode::JobCancelled,
        "running cancellation waiter",
    );
    assert_eq!(error.code(), RuntimeErrorCode::JobCancelled);
    // A late work settlement after cancellation is ignored.
    coordinator.finish(
        job_id,
        JobExecutionOutcome::Succeeded(HostValue::String("late".to_owned())),
    );
    assert_eq!(
        coordinator.record_host(job_id).map(|record| record.state()),
        Ok(JobState::Cancelled)
    );
}

#[test]
fn terminal_retention_evicts_the_oldest_record_but_settled_handles_still_wait() {
    let limits = match JobLimits::new(8, 1, 2) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let (coordinator, _event_log) = test_coordinator(limits);
    let plugin = test_plugin("plugin.retention");
    let generation = Generation::allocate();
    let mut handles = Vec::new();
    let mut ids = Vec::new();
    for index in 0..3 {
        let (job_id, handle) = submit(&coordinator, &plugin, generation, &format!("job-{index}"));
        let started = coordinator.start_ready();
        assert_eq!(started.len(), 1);
        coordinator.finish(
            job_id,
            JobExecutionOutcome::Succeeded(HostValue::Integer(index)),
        );
        ids.push(job_id);
        handles.push(handle);
    }
    expect_code(
        coordinator.record_host(ids[0]),
        RuntimeErrorCode::JobNotFound,
        "evicted terminal record",
    );
    assert!(coordinator.record_host(ids[1]).is_ok());
    assert!(coordinator.record_host(ids[2]).is_ok());
    assert_eq!(coordinator.list().len(), 2);
    let summary_ids: Vec<JobId> = coordinator
        .list()
        .into_iter()
        .map(|summary| summary.job_id())
        .collect();
    assert_eq!(summary_ids, [ids[1], ids[2]]);
    // The watch outcome was published before eviction, so an observer that
    // already held the handle still observes its terminal record.
    let settled = futures_block_on(handles.remove(0).wait());
    let record = settled;
    assert_eq!(
        record.map(|record| record.result().cloned()),
        Ok(Some(HostValue::Integer(0)))
    );
}

fn futures_block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    loop {
        let waker = std::task::Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut context = std::task::Context::from_waker(&waker);
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(output) => return output,
            std::task::Poll::Pending => std::thread::park(),
        }
    }
}

struct ThreadWaker(std::thread::Thread);

impl std::task::Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

#[test]
fn plugin_generation_revocation_cancels_its_jobs_and_leaves_peer_plugins_running() {
    let limits = match JobLimits::new(8, 1, 8) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let (coordinator, _event_log) = test_coordinator(limits);
    let plugin = test_plugin("plugin.revoke");
    let peer = test_plugin("plugin.peer");
    let generation = Generation::allocate();
    let peer_generation = Generation::allocate();
    let (revoked_id, revoked_handle) = submit(&coordinator, &plugin, generation, "revoked");
    let (peer_id, _peer_handle) = submit(&coordinator, &peer, peer_generation, "peer");
    let started = coordinator.start_ready();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].job_id, revoked_id);

    coordinator.revoke_plugin_generation(
        &plugin,
        generation,
        "the plugin activation ended before the job completed",
    );
    let error = expect_code(
        futures_block_on(revoked_handle.wait()),
        RuntimeErrorCode::JobCancelled,
        "revoked plugin waiter",
    );
    assert!(error.message().contains("plugin activation"));
    expect_code(
        coordinator.record_host(revoked_id),
        RuntimeErrorCode::JobNotFound,
        "revoked plugin job record removed",
    );
    expect_code(
        coordinator.submit(plugin.clone(), generation, spec("late"), job_noop_work()),
        RuntimeErrorCode::JobRejected,
        "submission after plugin generation revocation",
    );
    expect_code(
        coordinator.record_for_binding(&plugin, generation, revoked_id),
        RuntimeErrorCode::JobRejected,
        "stale generation record query",
    );
    let started = coordinator.start_ready();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].job_id, peer_id);
    coordinator.finish(
        peer_id,
        JobExecutionOutcome::Succeeded(HostValue::Bool(true)),
    );
    assert_eq!(
        coordinator
            .record_for_binding(&peer, peer_generation, peer_id)
            .map(|record| record.state()),
        Ok(JobState::Succeeded)
    );
}

#[test]
fn coordinator_close_cancels_waiters_clears_records_and_rejects_late_work() {
    let limits = match JobLimits::new(4, 1, 4) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let (coordinator, _event_log) = test_coordinator(limits);
    let plugin = test_plugin("plugin.close");
    let generation = Generation::allocate();
    let (job_id, handle) = submit(&coordinator, &plugin, generation, "closed");
    let started = coordinator.start_ready();
    assert_eq!(started.len(), 1);
    let cancellation = started[0].context.cancellation().clone();
    coordinator.close("the app instance stopped or was aborted");
    assert!(cancellation.is_cancelled());
    expect_code(
        futures_block_on(handle.wait()),
        RuntimeErrorCode::JobCancelled,
        "closed coordinator waiter",
    );
    expect_code(
        coordinator.record_host(job_id),
        RuntimeErrorCode::JobNotFound,
        "closed coordinator record",
    );
    expect_code(
        coordinator.cancel_host(job_id),
        RuntimeErrorCode::JobNotFound,
        "closed coordinator cancel",
    );
    expect_code(
        coordinator.submit(plugin.clone(), generation, spec("late"), job_noop_work()),
        RuntimeErrorCode::JobRejected,
        "closed coordinator submission",
    );
    assert!(coordinator.list().is_empty());
    coordinator.close("repeated close is a no-op");
}

#[test]
fn accepted_submission_is_fail_closed_when_durable_persistence_fails() {
    let tiny_limits = match EventLogLimits::new(ValueLimits::new(2, 4, 8), 8, 4, 8, 16) {
        Ok(limits) => limits,
        Err(error) => panic!("the test event log limits must be valid: {error}"),
    };
    let event_log = match EventLogService::in_memory_with_limits(tiny_limits) {
        Ok(service) => Arc::new(service),
        Err(error) => panic!("opening the test event log failed: {error}"),
    };
    let limits = match JobLimits::new(4, 1, 4) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let coordinator = test_coordinator_with(limits, ValueLimits::default(), Arc::clone(&event_log));
    let plugin = test_plugin("plugin.durable");
    let generation = Generation::allocate();
    // The runtime job payload envelope exceeds the event log value limits, so
    // the accepted `queued` append fails and no job becomes reachable.
    let error = expect_code(
        coordinator.submit(
            plugin.clone(),
            generation,
            spec("oversized-envelope"),
            job_noop_work(),
        ),
        RuntimeErrorCode::EventLogInvalid,
        "fail-closed durable submission",
    );
    assert!(!error.message().is_empty());
    assert!(coordinator.list().is_empty());
    assert!(coordinator.start_ready().is_empty());
}

#[test]
fn later_state_transition_durable_failures_are_best_effort() {
    let one_entry_limits = match EventLogLimits::new(ValueLimits::default(), 1, 4, 8, 16) {
        Ok(limits) => limits,
        Err(error) => panic!("the test event log limits must be valid: {error}"),
    };
    let event_log = match EventLogService::in_memory_with_limits(one_entry_limits) {
        Ok(service) => Arc::new(service),
        Err(error) => panic!("opening the test event log failed: {error}"),
    };
    let limits = match JobLimits::new(4, 1, 4) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let coordinator = test_coordinator_with(limits, ValueLimits::default(), Arc::clone(&event_log));
    let plugin = test_plugin("plugin.best-effort");
    let generation = Generation::allocate();
    let job_id = match coordinator.submit(
        plugin,
        generation,
        spec("quota-transition"),
        job_noop_work(),
    ) {
        Ok((receipt, _handle)) => receipt.job_id(),
        Err(error) => panic!("the accepted submission must persist its queued fact: {error}"),
    };
    let started = coordinator.start_ready();
    assert_eq!(started.len(), 1);
    coordinator.finish(
        job_id,
        JobExecutionOutcome::Succeeded(HostValue::Integer(7)),
    );
    let record = match coordinator.record_host(job_id) {
        Ok(record) => record,
        Err(error) => panic!("the job must complete despite failed transition appends: {error}"),
    };
    assert_eq!(record.state(), JobState::Succeeded);
    assert_eq!(record.result(), Some(&HostValue::Integer(7)));
    let transitions = durable_transitions(&event_log, &test_instance(1), job_id);
    assert_eq!(transitions.len(), 1);
    assert_eq!(transitions[0].1, "queued");
}

#[test]
fn binding_checks_reject_foreign_stale_and_malformed_job_operations() {
    let limits = match JobLimits::new(4, 1, 4) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let (coordinator, _event_log) = test_coordinator(limits);
    let owner = test_plugin("plugin.owner");
    let foreign = test_plugin("plugin.foreign");
    let generation = Generation::allocate();
    let foreign_generation = Generation::allocate();
    let (job_id, _handle) = submit(&coordinator, &owner, generation, "owned");

    expect_code(
        coordinator.record_for_binding(&foreign, foreign_generation, job_id),
        RuntimeErrorCode::JobRejected,
        "foreign record query",
    );
    expect_code(
        coordinator.record_for_binding(&owner, foreign_generation, job_id),
        RuntimeErrorCode::JobRejected,
        "stale generation record query",
    );
    expect_code(
        coordinator.cancel_for_binding(&foreign, foreign_generation, job_id, "foreign cancel"),
        RuntimeErrorCode::JobRejected,
        "foreign cancel",
    );
    expect_code(
        coordinator.subscribe_for_binding(&foreign, foreign_generation, job_id),
        RuntimeErrorCode::JobRejected,
        "foreign subscribe",
    );
    let summaries = match coordinator.list_for_binding(&owner, generation) {
        Ok(summaries) => summaries,
        Err(error) => panic!("listing owned summaries failed: {error}"),
    };
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].job_id(), job_id);
    assert!(coordinator
        .list_for_binding(&foreign, foreign_generation)
        .is_ok_and(|summaries| summaries.is_empty()));
    let forged = match JobId::new(job_id.value().saturating_add(100_000)) {
        Some(id) => id,
        None => panic!("the forged test id must be non-zero"),
    };
    expect_code(
        coordinator.record_for_binding(&owner, generation, forged),
        RuntimeErrorCode::JobRejected,
        "forged record query",
    );
    expect_code(
        coordinator.cancel_host(forged),
        RuntimeErrorCode::JobNotFound,
        "forged host cancel",
    );
    expect_code(
        coordinator.subscribe_host(forged),
        RuntimeErrorCode::JobNotFound,
        "forged host wait",
    );
    match coordinator.subscribe_for_binding(&owner, generation, job_id) {
        Ok(JobWaitStart::Waiting(_)) => {}
        other => panic!("the owned queued job must produce a waiter subscription: {other:?}"),
    }
}

#[test]
fn oversized_inputs_and_invalid_specs_are_rejected_before_acceptance() {
    let limits = match JobLimits::new(4, 1, 4) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let event_log = Arc::new(EventLogService::in_memory());
    let coordinator =
        test_coordinator_with(limits, ValueLimits::new(2, 2, 8), Arc::clone(&event_log));
    let plugin = test_plugin("plugin.bounds");
    let generation = Generation::allocate();
    let oversized = HostValue::Array(vec![
        HostValue::Integer(1),
        HostValue::Integer(2),
        HostValue::Integer(3),
    ]);
    let spec = match JobSpec::new("oversized", oversized) {
        Ok(spec) => spec,
        Err(error) => panic!("the test spec label is valid: {error}"),
    };
    expect_code(
        coordinator.submit(plugin.clone(), generation, spec, job_noop_work()),
        RuntimeErrorCode::JobRejected,
        "oversized input submission",
    );
    assert!(coordinator.list().is_empty());
    assert!(JobSpec::new("", HostValue::Null).is_err());
    assert!(validate_job_value(
        &HostValue::Float(f64::INFINITY),
        &ValueLimits::default(),
        "input"
    )
    .is_err());
    assert!(
        JobRecord::queued(
            match JobId::new(1) {
                Some(id) => id,
                None => panic!("one is non-zero"),
            },
            test_instance(1),
            plugin,
            generation,
            test_scope(),
            "queued".to_owned(),
        )
        .state()
            == JobState::Queued
    );
}

#[test]
fn revoking_a_staged_newer_generation_keeps_the_older_generation_serving() {
    let limits = match JobLimits::new(8, 1, 8) {
        Ok(limits) => limits,
        Err(error) => panic!("the test limits must be valid: {error}"),
    };
    let (coordinator, _event_log) = test_coordinator(limits);
    let plugin = test_plugin("plugin.staged-reload");
    let serving_generation = Generation::allocate();
    let staged_generation = Generation::allocate();
    assert!(staged_generation > serving_generation);
    let (running_id, running_handle) =
        submit(&coordinator, &plugin, serving_generation, "serving-running");
    let (queued_id, _queued_handle) =
        submit(&coordinator, &plugin, serving_generation, "serving-queued");
    let started = coordinator.start_ready();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].job_id, running_id);
    let cancellation = started[0].context.cancellation().clone();

    // A failed staged activation rolls back its own generation only.
    coordinator.revoke_plugin_generation(
        &plugin,
        staged_generation,
        "the staged activation rollback ended before the job completed",
    );

    assert!(
        !cancellation.is_cancelled(),
        "a staged rollback must not cancel the still-serving generation's running job"
    );
    assert_eq!(
        coordinator
            .record_for_binding(&plugin, serving_generation, running_id)
            .map(|record| record.state()),
        Ok(JobState::Running),
        "the serving generation's job stays readable"
    );
    let summaries = match coordinator.list_for_binding(&plugin, serving_generation) {
        Ok(summaries) => summaries,
        Err(error) => panic!("listing the serving generation failed: {error}"),
    };
    assert_eq!(summaries.len(), 2);
    let (late_id, _late_handle) = submit(&coordinator, &plugin, serving_generation, "serving-late");
    assert_eq!(
        coordinator
            .record_for_binding(&plugin, serving_generation, late_id)
            .map(|record| record.state()),
        Ok(JobState::Queued)
    );
    assert!(
        coordinator
            .cancel_for_binding(
                &plugin,
                serving_generation,
                queued_id,
                "cancelled by caller"
            )
            .is_ok_and(|cancelled| cancelled),
        "the serving generation can still cancel its own queued job"
    );
    match coordinator.subscribe_for_binding(&plugin, serving_generation, running_id) {
        Ok(JobWaitStart::Waiting(_)) => {}
        other => panic!("the serving generation must still subscribe to its job: {other:?}"),
    }
    coordinator.finish(
        running_id,
        JobExecutionOutcome::Succeeded(HostValue::Bool(true)),
    );
    let record = match futures_block_on(running_handle.wait()) {
        Ok(record) => record,
        Err(error) => panic!("the serving generation waiter failed: {error}"),
    };
    assert_eq!(record.state(), JobState::Succeeded);
    let started = coordinator.start_ready();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].job_id, late_id);

    expect_code(
        coordinator.submit(
            plugin.clone(),
            staged_generation,
            spec("staged-late"),
            job_noop_work(),
        ),
        RuntimeErrorCode::JobRejected,
        "the rolled-back staged generation stays tombstoned",
    );
    expect_code(
        coordinator.record_for_binding(&plugin, staged_generation, running_id),
        RuntimeErrorCode::JobRejected,
        "the rolled-back staged generation stays rejected",
    );
}

#[test]
fn stale_generation_after_newer_live_generation_remains_rejected_by_watermark() {
    let (coordinator, _event_log) = test_coordinator(JobLimits::default());
    let plugin = test_plugin("lua.jobs.watermark");
    let old_generation = Generation::allocate();
    let new_generation = Generation::allocate();
    let (_old_id, _old_handle) = submit(&coordinator, &plugin, old_generation, "old");
    coordinator.revoke_plugin_generation(&plugin, old_generation, "activation reloaded");
    expect_code(
        coordinator.submit(
            plugin.clone(),
            old_generation,
            spec("late-old"),
            job_noop_work(),
        ),
        RuntimeErrorCode::JobRejected,
        "the exact revoked generation is rejected",
    );
    let (_new_id, _new_handle) = submit(&coordinator, &plugin, new_generation, "new");
    expect_code(
        coordinator.submit(
            plugin.clone(),
            old_generation,
            spec("stale-old"),
            job_noop_work(),
        ),
        RuntimeErrorCode::JobRejected,
        "a generation older than the observed live generation is rejected after prune",
    );
}
