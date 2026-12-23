//! Deterministic tests for the background runtime bridge.
//!
//! Every test drives the real bridge thread and Rune's headless `App`/`Runtime`
//! through `AppHandle::update_if`; only the runtime driver is replaced by a
//! controllable fake so gates, stale snapshots and errors need no sleeps.

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use freya_runtime::{
    AppInstanceId, ApprovalDecision, HostValue, InteractionRequestId, InteractionResolution,
    InteractionResponse, InteractionToken, LuaPackage, PackageSource, PendingInteraction,
    PendingInteractionSnapshot, RunEvent, RunEventKind, RunEventSequence, RunEventStreamOutcome,
    RunId, RunInputSequence, RunState, RunSteerReceipt, RunSteerRequest, RunStreamChunk,
    RunToolProgress, RuntimeError, RuntimeErrorCode, UiActionRequest, UiActionToken,
    UiContributionId, UiKey, UiNode, UiRenderFailure, UiRenderGeneration, UiSlot, UiSnapshot,
    UiStyle, UiTree, UiViewSnapshot,
};
use rune::{text, App, AppHandle, AppSpec, Cx, El, Env, Runtime as RuneRuntime};

use super::{
    BridgeConfig, BridgeDiagnosticKind, BridgeDriver, BridgeFuture, BridgePresentation,
    BridgeStartedRun, BridgeStatus, BridgeSubmitError, BridgeUiState, RuntimeBridge,
    MAX_BRIDGE_DIAGNOSTICS,
};
use crate::presentation::UiActionSink;
use crate::run::{MAX_RUN_PRESENTED_EVENTS, MAX_RUN_STREAM_TEXT_BYTES};
use rune::TextEdit;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn snapshot_for(instance: &AppInstanceId, revision: u64, content: &str) -> UiSnapshot {
    let view = UiViewSnapshot::new(
        UiContributionId::from("test.main"),
        UiSlot::Main,
        Some("Test".to_owned()),
        UiTree::new(UiNode::Text {
            key: UiKey::new("root"),
            text: content.to_owned(),
            style: UiStyle::default(),
        }),
    );
    UiSnapshot::new(instance.clone(), revision, vec![view])
}

fn snapshot_with_button(
    instance: &AppInstanceId,
    revision: u64,
    token: UiActionToken,
) -> UiSnapshot {
    let view = UiViewSnapshot::new(
        UiContributionId::from("test.main"),
        UiSlot::Main,
        Some("Test".to_owned()),
        UiTree::new(UiNode::Button {
            key: UiKey::new("root"),
            label: "Go".to_owned(),
            action: token,
            draft_input: None,
            style: UiStyle::default(),
        }),
    );
    UiSnapshot::new(instance.clone(), revision, vec![view])
}

fn snapshot_text(snapshot: &UiSnapshot) -> &str {
    let Some(view) = snapshot.views().first() else {
        return "";
    };
    match view.tree().root() {
        UiNode::Text { text, .. } => text,
        _ => "",
    }
}

fn test_package(name: &str) -> LuaPackage {
    LuaPackage::new(name, "1.0.0").with_source(PackageSource::inline(
        "freya.app.command('noop', function() return true end)",
        format!("@{name}/init.lua"),
    ))
}

#[derive(Clone, Default)]
struct Gate {
    inner: Arc<GateInner>,
}

#[derive(Default)]
struct GateInner {
    state: Mutex<GateState>,
    alive: AtomicUsize,
}

#[derive(Default)]
struct GateState {
    open: bool,
    wakers: Vec<Waker>,
}

impl Gate {
    fn new() -> Self {
        Self::default()
    }

    fn open(&self) {
        let wakers = {
            let mut state = lock(&self.inner.state);
            state.open = true;
            std::mem::take(&mut state.wakers)
        };
        for waker in wakers {
            waker.wake();
        }
    }

    fn wait(&self) -> GateFuture {
        let _previous = self.inner.alive.fetch_add(1, Ordering::AcqRel);
        GateFuture { gate: self.clone() }
    }

    fn live_waits(&self) -> usize {
        self.inner.alive.load(Ordering::Acquire)
    }
}

struct GateFuture {
    gate: Gate,
}

impl Future for GateFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = lock(&self.gate.inner.state);
        if state.open {
            Poll::Ready(())
        } else {
            state.wakers.push(cx.waker().clone());
            Poll::Pending
        }
    }
}

impl Drop for GateFuture {
    fn drop(&mut self) {
        let _previous = self.gate.inner.alive.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Debug, PartialEq)]
enum DriverEvent {
    Start,
    Stop,
    UiSnapshot(AppInstanceId),
    WaitArmed {
        instance: AppInstanceId,
        seen_revision: u64,
    },
    Action(UiActionToken),
    RunStart {
        instance: AppInstanceId,
        run: RunId,
        command: String,
        input: HostValue,
    },
    RunSteer {
        run: RunId,
        input: HostValue,
    },
    RunCancel(RunId),
    RunWait {
        run: RunId,
        since: RunEventSequence,
    },
}

struct FakeInstance {
    snapshot: UiSnapshot,
    stopped: bool,
}

struct BackendState {
    instances: BTreeMap<AppInstanceId, FakeInstance>,
    waiters: Vec<(AppInstanceId, Waker)>,
    wait_outcomes: VecDeque<Result<UiSnapshot, RuntimeError>>,
    interactions: BTreeMap<AppInstanceId, PendingInteractionSnapshot>,
    interaction_waiters: Vec<(AppInstanceId, Waker)>,
    interaction_responses: Vec<(InteractionToken, ApprovalDecision)>,
    interaction_error: Option<RuntimeError>,
    recorded_actions: Vec<UiActionToken>,
    action_outcomes: VecDeque<Result<(), RuntimeError>>,
    render_failures: BTreeMap<AppInstanceId, Vec<UiRenderFailure>>,
    start_error: Option<RuntimeError>,
    stop_error: Option<RuntimeError>,
    start_gate: Option<Gate>,
    stop_gate: Option<Gate>,
    action_gate: Option<Gate>,
    next_instance: u64,
    initial_revision: u64,
    initial_text: String,
    run_start_requests: Vec<(AppInstanceId, String, HostValue)>,
    run_steer_requests: Vec<RunSteerRequest>,
    run_cancel_requests: Vec<RunId>,
    run_start_error: Option<RuntimeError>,
    run_steer_error: Option<RuntimeError>,
    run_streams: BTreeMap<RunId, VecDeque<Result<RunEventStreamOutcome, RuntimeError>>>,
    run_stream_waiters: Vec<(RunId, Waker)>,
    run_completions: BTreeMap<RunId, Result<(), RuntimeError>>,
    run_completion_waiters: Vec<(RunId, Waker)>,
    next_run: u64,
    next_steer_sequence: BTreeMap<RunId, u64>,
}

impl Default for BackendState {
    fn default() -> Self {
        Self {
            instances: BTreeMap::new(),
            waiters: Vec::new(),
            wait_outcomes: VecDeque::new(),
            interactions: BTreeMap::new(),
            interaction_waiters: Vec::new(),
            interaction_responses: Vec::new(),
            interaction_error: None,
            recorded_actions: Vec::new(),
            action_outcomes: VecDeque::new(),
            render_failures: BTreeMap::new(),
            start_error: None,
            stop_error: None,
            start_gate: None,
            stop_gate: None,
            action_gate: None,
            next_instance: 1,
            initial_revision: 1,
            initial_text: "initial".to_owned(),
            run_start_requests: Vec::new(),
            run_steer_requests: Vec::new(),
            run_cancel_requests: Vec::new(),
            run_start_error: None,
            run_steer_error: None,
            run_streams: BTreeMap::new(),
            run_stream_waiters: Vec::new(),
            run_completions: BTreeMap::new(),
            run_completion_waiters: Vec::new(),
            next_run: 1,
            next_steer_sequence: BTreeMap::new(),
        }
    }
}

struct TestBackend {
    state: Mutex<BackendState>,
    events: Sender<DriverEvent>,
    wait_alive: AtomicUsize,
    run_wait_alive: AtomicUsize,
    run_completion_alive: AtomicUsize,
    completed_actions: AtomicUsize,
}

impl TestBackend {
    fn emit(&self, event: DriverEvent) {
        let _sent = self.events.send(event);
    }

    fn set_start_gate(&self, gate: Option<Gate>) {
        lock(&self.state).start_gate = gate;
    }

    fn set_stop_gate(&self, gate: Option<Gate>) {
        lock(&self.state).stop_gate = gate;
    }

    fn set_action_gate(&self, gate: Option<Gate>) {
        lock(&self.state).action_gate = gate;
    }

    fn set_start_error(&self, error: Option<RuntimeError>) {
        lock(&self.state).start_error = error;
    }

    fn push_action_outcome(&self, outcome: Result<(), RuntimeError>) {
        lock(&self.state).action_outcomes.push_back(outcome);
    }

    fn push_wait_outcome(&self, outcome: Result<UiSnapshot, RuntimeError>) {
        lock(&self.state).wait_outcomes.push_back(outcome);
    }

    fn set_render_failures(&self, instance: &AppInstanceId, failures: Vec<UiRenderFailure>) {
        let _previous = lock(&self.state)
            .render_failures
            .insert(instance.clone(), failures);
    }

    fn render_failures(
        &self,
        instance: &AppInstanceId,
    ) -> Result<Vec<UiRenderFailure>, RuntimeError> {
        let state = lock(&self.state);
        match state.instances.get(instance) {
            None => Err(RuntimeError::new(
                RuntimeErrorCode::InstanceNotFound,
                "app instance is not running",
            )),
            Some(entry) if entry.stopped => Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                "app instance has stopped",
            )),
            Some(_) => Ok(state
                .render_failures
                .get(instance)
                .cloned()
                .unwrap_or_default()),
        }
    }

    fn recorded_actions(&self) -> Vec<UiActionToken> {
        lock(&self.state).recorded_actions.clone()
    }

    fn set_interaction_error(&self, error: Option<RuntimeError>) {
        lock(&self.state).interaction_error = error;
    }

    fn interaction_responses(&self) -> Vec<(InteractionToken, ApprovalDecision)> {
        lock(&self.state).interaction_responses.clone()
    }

    fn wait_alive(&self) -> usize {
        self.wait_alive.load(Ordering::Acquire)
    }

    fn run_wait_alive(&self) -> usize {
        self.run_wait_alive.load(Ordering::Acquire)
    }

    fn run_completion_alive(&self) -> usize {
        self.run_completion_alive.load(Ordering::Acquire)
    }

    fn set_run_start_error(&self, error: Option<RuntimeError>) {
        lock(&self.state).run_start_error = error;
    }

    fn set_run_steer_error(&self, error: Option<RuntimeError>) {
        lock(&self.state).run_steer_error = error;
    }

    fn run_start_requests(&self) -> Vec<(AppInstanceId, String, HostValue)> {
        lock(&self.state).run_start_requests.clone()
    }

    fn run_steer_requests(&self) -> Vec<RunSteerRequest> {
        lock(&self.state).run_steer_requests.clone()
    }

    fn run_cancel_requests(&self) -> Vec<RunId> {
        lock(&self.state).run_cancel_requests.clone()
    }

    fn create_run(
        &self,
        instance: AppInstanceId,
        command: String,
        input: HostValue,
    ) -> Result<RunId, RuntimeError> {
        let mut state = lock(&self.state);
        if let Some(error) = state.run_start_error.clone() {
            return Err(error);
        }
        let sequence = state.next_run;
        state.next_run += 1;
        let run_id = RunId::for_test(sequence);
        state.run_start_requests.push((instance, command, input));
        let _previous = state.run_streams.entry(run_id.clone()).or_default();
        Ok(run_id)
    }

    fn steer_run(&self, request: RunSteerRequest) -> Result<RunSteerReceipt, RuntimeError> {
        let mut state = lock(&self.state);
        state.run_steer_requests.push(request.clone());
        if let Some(error) = state.run_steer_error.clone() {
            return Err(error);
        }
        let run_id = request.run_id().clone();
        let sequence = state.next_steer_sequence.entry(run_id.clone()).or_insert(0);
        *sequence += 1;
        let input_sequence = match freya_runtime::RunInputSequence::new(*sequence) {
            Some(sequence) => sequence,
            None => panic!("the fake steer sequence must be non-zero"),
        };
        Ok(RunSteerReceipt::new(run_id, input_sequence))
    }

    fn cancel_run(&self, run: &RunId) -> bool {
        lock(&self.state).run_cancel_requests.push(run.clone());
        true
    }

    fn publish_run_outcome(
        &self,
        run: &RunId,
        outcome: Result<RunEventStreamOutcome, RuntimeError>,
    ) {
        let wakers = {
            let mut state = lock(&self.state);
            state
                .run_streams
                .entry(run.clone())
                .or_default()
                .push_back(outcome);
            let mut wakers = Vec::new();
            let mut remaining = Vec::new();
            for (waiting, waker) in state.run_stream_waiters.drain(..) {
                if &waiting == run {
                    wakers.push(waker);
                } else {
                    remaining.push((waiting, waker));
                }
            }
            state.run_stream_waiters = remaining;
            wakers
        };
        wake_all(wakers);
    }

    fn publish_run_event(&self, run: &RunId, event: RunEvent) {
        self.publish_run_outcome(run, Ok(RunEventStreamOutcome::Event(event)));
    }

    fn complete_run(&self, run: &RunId, outcome: Result<(), RuntimeError>) {
        let wakers = {
            let mut state = lock(&self.state);
            let _previous = state.run_completions.insert(run.clone(), outcome);
            let mut wakers = Vec::new();
            let mut remaining = Vec::new();
            for (waiting, waker) in state.run_completion_waiters.drain(..) {
                if &waiting == run {
                    wakers.push(waker);
                } else {
                    remaining.push((waiting, waker));
                }
            }
            state.run_completion_waiters = remaining;
            wakers
        };
        wake_all(wakers);
    }

    fn poll_run_event(
        &self,
        run: &RunId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<RunEventStreamOutcome, RuntimeError>> {
        let mut state = lock(&self.state);
        if let Some(queue) = state.run_streams.get_mut(run) {
            if let Some(outcome) = queue.pop_front() {
                return Poll::Ready(outcome);
            }
        }
        state
            .run_stream_waiters
            .push((run.clone(), cx.waker().clone()));
        Poll::Pending
    }

    fn poll_run_completion(
        &self,
        run: &RunId,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), RuntimeError>> {
        let mut state = lock(&self.state);
        if let Some(outcome) = state.run_completions.remove(run) {
            return Poll::Ready(outcome);
        }
        state
            .run_completion_waiters
            .push((run.clone(), cx.waker().clone()));
        Poll::Pending
    }

    fn publish_revision(&self, instance: &AppInstanceId, revision: u64, content: &str) {
        self.publish_snapshot(snapshot_for(instance, revision, content));
    }

    fn publish_snapshot(&self, snapshot: UiSnapshot) {
        let wakers = {
            let mut state = lock(&self.state);
            let instance = snapshot.instance_id().clone();
            match state.instances.get_mut(&instance) {
                Some(entry) => entry.snapshot = snapshot,
                None => {
                    let _previous = state.instances.insert(
                        instance,
                        FakeInstance {
                            snapshot,
                            stopped: false,
                        },
                    );
                }
            }
            drain_waiters(&mut state)
        };
        wake_all(wakers);
    }

    fn publish_interactions(&self, snapshot: PendingInteractionSnapshot) {
        let wakers = {
            let mut state = lock(&self.state);
            let _previous = state
                .interactions
                .insert(snapshot.instance_id().clone(), snapshot);
            drain_interaction_waiters(&mut state)
        };
        wake_all(wakers);
    }

    fn stop_externally(&self, instance: &AppInstanceId) {
        let wakers = {
            let mut state = lock(&self.state);
            if let Some(entry) = state.instances.get_mut(instance) {
                entry.stopped = true;
            }
            let mut wakers = drain_waiters(&mut state);
            wakers.extend(drain_interaction_waiters(&mut state));
            wakers
        };
        wake_all(wakers);
    }

    fn wake_waiters(&self) {
        let wakers = {
            let mut state = lock(&self.state);
            let mut wakers = drain_waiters(&mut state);
            wakers.extend(drain_interaction_waiters(&mut state));
            wakers
        };
        wake_all(wakers);
    }

    fn ui_snapshot(&self, instance: &AppInstanceId) -> Result<UiSnapshot, RuntimeError> {
        let state = lock(&self.state);
        match state.instances.get(instance) {
            None => Err(RuntimeError::new(
                RuntimeErrorCode::InstanceNotFound,
                "app instance is not running",
            )),
            Some(entry) if entry.stopped => Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                "app instance has stopped",
            )),
            Some(entry) => Ok(entry.snapshot.clone()),
        }
    }

    fn complete_start(&self) -> Result<AppInstanceId, RuntimeError> {
        let mut state = lock(&self.state);
        if let Some(error) = state.start_error.clone() {
            return Err(error);
        }
        let sequence = state.next_instance;
        state.next_instance += 1;
        let instance = AppInstanceId::for_test(sequence);
        let snapshot = snapshot_for(&instance, state.initial_revision, &state.initial_text);
        let _previous = state.instances.insert(
            instance.clone(),
            FakeInstance {
                snapshot,
                stopped: false,
            },
        );
        Ok(instance)
    }

    fn complete_stop(&self, instance: &AppInstanceId) -> Result<(), RuntimeError> {
        let (outcome, wakers) = {
            let mut state = lock(&self.state);
            if let Some(entry) = state.instances.get_mut(instance) {
                entry.stopped = true;
            }
            let outcome = match state.stop_error.clone() {
                Some(error) => Err(error),
                None => Ok(()),
            };
            let mut wakers = drain_waiters(&mut state);
            wakers.extend(drain_interaction_waiters(&mut state));
            (outcome, wakers)
        };
        wake_all(wakers);
        outcome
    }

    fn complete_action(&self) -> Result<(), RuntimeError> {
        let outcome = {
            let mut state = lock(&self.state);
            match state.action_outcomes.pop_front() {
                Some(outcome) => outcome,
                None => Ok(()),
            }
        };
        let _previous = self.completed_actions.fetch_add(1, Ordering::AcqRel);
        outcome
    }

    fn completed_actions(&self) -> usize {
        self.completed_actions.load(Ordering::Acquire)
    }

    fn poll_wait(
        &self,
        instance: &AppInstanceId,
        seen_revision: u64,
        cx: &mut Context<'_>,
    ) -> Poll<Result<UiSnapshot, RuntimeError>> {
        let mut state = lock(&self.state);
        if let Some(outcome) = state.wait_outcomes.pop_front() {
            return Poll::Ready(outcome);
        }
        let immediate = match state.instances.get(instance) {
            None => Some(Err(RuntimeError::new(
                RuntimeErrorCode::InstanceNotFound,
                "app instance is not running",
            ))),
            Some(entry) if entry.stopped => Some(Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                "app instance has stopped",
            ))),
            Some(entry) if entry.snapshot.revision() != seen_revision => {
                Some(Ok(entry.snapshot.clone()))
            }
            Some(_) => None,
        };
        if let Some(outcome) = immediate {
            return Poll::Ready(outcome);
        }
        state.waiters.push((instance.clone(), cx.waker().clone()));
        Poll::Pending
    }

    fn interaction_snapshot(
        &self,
        instance: &AppInstanceId,
    ) -> Result<PendingInteractionSnapshot, RuntimeError> {
        let state = lock(&self.state);
        match state.instances.get(instance) {
            None => Err(RuntimeError::new(
                RuntimeErrorCode::InstanceNotFound,
                "app instance is not running",
            )),
            Some(entry) if entry.stopped => Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                "app instance has stopped",
            )),
            Some(_) => Ok(state
                .interactions
                .get(instance)
                .cloned()
                .unwrap_or_else(|| {
                    PendingInteractionSnapshot::for_test(instance.clone(), 0, Vec::new())
                })),
        }
    }

    fn poll_interaction_wait(
        &self,
        instance: &AppInstanceId,
        seen_revision: u64,
        cx: &mut Context<'_>,
    ) -> Poll<Result<PendingInteractionSnapshot, RuntimeError>> {
        let mut state = lock(&self.state);
        let immediate = match state.instances.get(instance) {
            None => Some(Err(RuntimeError::new(
                RuntimeErrorCode::InstanceNotFound,
                "app instance is not running",
            ))),
            Some(entry) if entry.stopped => Some(Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                "app instance has stopped",
            ))),
            Some(_) => {
                let snapshot = state
                    .interactions
                    .get(instance)
                    .cloned()
                    .unwrap_or_else(|| {
                        PendingInteractionSnapshot::for_test(instance.clone(), 0, Vec::new())
                    });
                if snapshot.revision() != seen_revision {
                    Some(Ok(snapshot))
                } else {
                    None
                }
            }
        };
        if let Some(outcome) = immediate {
            return Poll::Ready(outcome);
        }
        state
            .interaction_waiters
            .push((instance.clone(), cx.waker().clone()));
        Poll::Pending
    }

    fn resolve_interaction(
        &self,
        instance: &AppInstanceId,
        response: InteractionResponse,
    ) -> Result<InteractionResolution, RuntimeError> {
        let mut state = lock(&self.state);
        match state.instances.get(instance) {
            None => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InstanceNotFound,
                    "app instance is not running",
                ))
            }
            Some(entry) if entry.stopped => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InstanceStopped,
                    "app instance has stopped",
                ))
            }
            Some(_) => {}
        }
        if let Some(error) = state.interaction_error.clone() {
            return Err(error);
        }
        state
            .interaction_responses
            .push((response.token(), response.decision()));
        let request_id = match InteractionRequestId::new(1) {
            Some(request_id) => request_id,
            None => panic!("test interaction request identity must be non-zero"),
        };
        Ok(InteractionResolution::for_test(
            request_id,
            response.decision(),
        ))
    }
}

fn drain_waiters(state: &mut BackendState) -> Vec<Waker> {
    state.waiters.drain(..).map(|(_, waker)| waker).collect()
}

fn drain_interaction_waiters(state: &mut BackendState) -> Vec<Waker> {
    state
        .interaction_waiters
        .drain(..)
        .map(|(_, waker)| waker)
        .collect()
}

fn wake_all(wakers: Vec<Waker>) {
    for waker in wakers {
        waker.wake();
    }
}

struct FakeWaitFuture {
    backend: Arc<TestBackend>,
    instance: AppInstanceId,
    seen_revision: u64,
}

impl Future for FakeWaitFuture {
    type Output = Result<UiSnapshot, RuntimeError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.backend
            .poll_wait(&this.instance, this.seen_revision, cx)
    }
}

impl Drop for FakeWaitFuture {
    fn drop(&mut self) {
        let _previous = self.backend.wait_alive.fetch_sub(1, Ordering::AcqRel);
    }
}

struct FakeInteractionWaitFuture {
    backend: Arc<TestBackend>,
    instance: AppInstanceId,
    seen_revision: u64,
}

impl Future for FakeInteractionWaitFuture {
    type Output = Result<PendingInteractionSnapshot, RuntimeError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.backend
            .poll_interaction_wait(&this.instance, this.seen_revision, cx)
    }
}

struct TestDriver {
    backend: Arc<TestBackend>,
}

struct FakeRunEventWaitFuture {
    backend: Arc<TestBackend>,
    run: RunId,
}

impl Future for FakeRunEventWaitFuture {
    type Output = Result<RunEventStreamOutcome, RuntimeError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.backend.poll_run_event(&this.run, cx)
    }
}

impl Drop for FakeRunEventWaitFuture {
    fn drop(&mut self) {
        let _previous = self.backend.run_wait_alive.fetch_sub(1, Ordering::AcqRel);
    }
}

struct FakeRunCompletionFuture {
    backend: Arc<TestBackend>,
    run: RunId,
}

impl Future for FakeRunCompletionFuture {
    type Output = Result<(), RuntimeError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.backend.poll_run_completion(&this.run, cx)
    }
}

impl Drop for FakeRunCompletionFuture {
    fn drop(&mut self) {
        let _previous = self
            .backend
            .run_completion_alive
            .fetch_sub(1, Ordering::AcqRel);
    }
}

impl BridgeDriver for TestDriver {
    fn start_app(
        &self,
        _app: LuaPackage,
        _plugins: Vec<LuaPackage>,
    ) -> BridgeFuture<Result<AppInstanceId, RuntimeError>> {
        let gate_wait = lock(&self.backend.state)
            .start_gate
            .clone()
            .map(|gate| gate.wait());
        let backend = Arc::clone(&self.backend);
        self.backend.emit(DriverEvent::Start);
        Box::pin(async move {
            if let Some(wait) = gate_wait {
                wait.await;
            }
            backend.complete_start()
        })
    }

    fn stop_app(&self, instance: AppInstanceId) -> BridgeFuture<Result<(), RuntimeError>> {
        let gate_wait = lock(&self.backend.state)
            .stop_gate
            .clone()
            .map(|gate| gate.wait());
        let backend = Arc::clone(&self.backend);
        self.backend.emit(DriverEvent::Stop);
        Box::pin(async move {
            if let Some(wait) = gate_wait {
                wait.await;
            }
            backend.complete_stop(&instance)
        })
    }

    fn ui_snapshot(&self, instance: &AppInstanceId) -> Result<UiSnapshot, RuntimeError> {
        self.backend.emit(DriverEvent::UiSnapshot(instance.clone()));
        self.backend.ui_snapshot(instance)
    }

    fn wait_ui_snapshot(
        &self,
        instance: AppInstanceId,
        seen_revision: u64,
    ) -> BridgeFuture<Result<UiSnapshot, RuntimeError>> {
        let _previous = self.backend.wait_alive.fetch_add(1, Ordering::AcqRel);
        self.backend.emit(DriverEvent::WaitArmed {
            instance: instance.clone(),
            seen_revision,
        });
        Box::pin(FakeWaitFuture {
            backend: Arc::clone(&self.backend),
            instance,
            seen_revision,
        })
    }

    fn dispatch_ui_action(
        &self,
        request: UiActionRequest,
    ) -> BridgeFuture<Result<(), RuntimeError>> {
        let token = request.token();
        let gate_wait = lock(&self.backend.state)
            .action_gate
            .clone()
            .map(|gate| gate.wait());
        let backend = Arc::clone(&self.backend);
        {
            let mut state = lock(&self.backend.state);
            state.recorded_actions.push(token);
        }
        self.backend.emit(DriverEvent::Action(token));
        Box::pin(async move {
            if let Some(wait) = gate_wait {
                wait.await;
            }
            backend.complete_action()
        })
    }

    fn ui_render_failures(
        &self,
        instance: &AppInstanceId,
    ) -> Result<Vec<UiRenderFailure>, RuntimeError> {
        self.backend.render_failures(instance)
    }

    fn pending_interaction_snapshot(
        &self,
        instance: &AppInstanceId,
    ) -> Result<PendingInteractionSnapshot, RuntimeError> {
        self.backend.interaction_snapshot(instance)
    }

    fn wait_pending_interaction_snapshot(
        &self,
        instance: AppInstanceId,
        seen_revision: u64,
    ) -> BridgeFuture<Result<PendingInteractionSnapshot, RuntimeError>> {
        Box::pin(FakeInteractionWaitFuture {
            backend: Arc::clone(&self.backend),
            instance,
            seen_revision,
        })
    }

    fn resolve_interaction(
        &self,
        instance: &AppInstanceId,
        response: InteractionResponse,
    ) -> Result<InteractionResolution, RuntimeError> {
        self.backend.resolve_interaction(instance, response)
    }

    fn start_run(
        &self,
        instance: &AppInstanceId,
        command: String,
        input: HostValue,
    ) -> Result<BridgeStartedRun, RuntimeError> {
        let run_id = self
            .backend
            .create_run(instance.clone(), command.clone(), input.clone())?;
        self.backend.emit(DriverEvent::RunStart {
            instance: instance.clone(),
            run: run_id.clone(),
            command,
            input,
        });
        let _previous = self
            .backend
            .run_completion_alive
            .fetch_add(1, Ordering::AcqRel);
        Ok(BridgeStartedRun::new(
            run_id.clone(),
            Box::pin(FakeRunCompletionFuture {
                backend: Arc::clone(&self.backend),
                run: run_id,
            }),
        ))
    }

    fn steer_run(&self, request: RunSteerRequest) -> Result<RunSteerReceipt, RuntimeError> {
        let run = request.run_id().clone();
        let input = request.input().clone();
        let result = self.backend.steer_run(request);
        self.backend.emit(DriverEvent::RunSteer { run, input });
        result
    }

    fn cancel_run(&self, run: &RunId) -> bool {
        let cancelled = self.backend.cancel_run(run);
        self.backend.emit(DriverEvent::RunCancel(run.clone()));
        cancelled
    }

    fn wait_run_event(
        &self,
        run: RunId,
        since: RunEventSequence,
    ) -> BridgeFuture<Result<RunEventStreamOutcome, RuntimeError>> {
        let _previous = self.backend.run_wait_alive.fetch_add(1, Ordering::AcqRel);
        self.backend.emit(DriverEvent::RunWait {
            run: run.clone(),
            since,
        });
        Box::pin(FakeRunEventWaitFuture {
            backend: Arc::clone(&self.backend),
            run,
        })
    }
}

struct TestHarness {
    driver: Arc<TestDriver>,
    events: Receiver<DriverEvent>,
}

impl TestHarness {
    fn new() -> Self {
        let (events, receiver) = mpsc::channel();
        let backend = Arc::new(TestBackend {
            state: Mutex::new(BackendState::default()),
            events,
            wait_alive: AtomicUsize::new(0),
            run_wait_alive: AtomicUsize::new(0),
            run_completion_alive: AtomicUsize::new(0),
            completed_actions: AtomicUsize::new(0),
        });
        Self {
            driver: Arc::new(TestDriver { backend }),
            events: receiver,
        }
    }

    fn backend(&self) -> &TestBackend {
        &self.driver.backend
    }

    fn next_event(&self) -> DriverEvent {
        match self.events.recv_timeout(Duration::from_secs(10)) {
            Ok(event) => event,
            Err(error) => panic!("timed out waiting for a bridge driver event: {error}"),
        }
    }

    fn wait_for(&self, mut matches: impl FnMut(&DriverEvent) -> bool) -> DriverEvent {
        loop {
            let event = self.next_event();
            if matches(&event) {
                return event;
            }
        }
    }

    fn wait_for_wait_armed(&self) -> (AppInstanceId, u64) {
        match self.wait_for(|event| matches!(event, DriverEvent::WaitArmed { .. })) {
            DriverEvent::WaitArmed {
                instance,
                seen_revision,
            } => (instance, seen_revision),
            _ => panic!("expected a WaitArmed event"),
        }
    }

    fn wait_for_action(&self) -> UiActionToken {
        match self.wait_for(|event| matches!(event, DriverEvent::Action(_))) {
            DriverEvent::Action(token) => token,
            _ => panic!("expected an Action event"),
        }
    }
}

#[derive(Default)]
struct TestUiState {
    presentation: BridgePresentation,
    apply_calls: usize,
    apply_thread: Option<ThreadId>,
    view_revision: Cell<Option<u64>>,
}

impl BridgeUiState for TestUiState {
    fn bridge_presentation_mut(&mut self) -> &mut BridgePresentation {
        self.apply_calls += 1;
        self.apply_thread = Some(thread::current().id());
        &mut self.presentation
    }
}

fn test_state() -> TestUiState {
    TestUiState::default()
}

fn test_view(state: &TestUiState, _cx: &mut Cx<TestUiState>) -> El {
    let label = match state.presentation.snapshot() {
        Some(snapshot) => {
            state.view_revision.set(Some(snapshot.revision()));
            format!("rev {}", snapshot.revision())
        }
        None => {
            state.view_revision.set(None);
            "idle".to_owned()
        }
    };
    text(label)
}

fn test_app() -> (App<TestUiState>, AppHandle<TestUiState>) {
    let spec = AppSpec::new(
        "freya-rune-bridge-test",
        (240.0, 160.0),
        test_state,
        test_view,
    );
    let app = App::new(spec);
    let handle = app.handle();
    (app, handle)
}

struct BridgeFixture {
    bridge: RuntimeBridge,
    harness: TestHarness,
    rune: RuneRuntime<TestUiState>,
}

fn setup(config: BridgeConfig) -> BridgeFixture {
    let (app, handle) = test_app();
    let harness = TestHarness::new();
    let driver: Arc<dyn BridgeDriver> = harness.driver.clone();
    let bridge = match RuntimeBridge::with_driver(handle, driver, config) {
        Ok(bridge) => bridge,
        Err(error) => panic!("failed to start the bridge: {error}"),
    };
    let rune = app.headless_runtime((240.0, 160.0), Env::default());
    BridgeFixture {
        bridge,
        harness,
        rune,
    }
}

fn action_request(token: UiActionToken) -> UiActionRequest {
    UiActionRequest::new(token, HostValue::Null)
}

fn run_sequence(sequence: u64) -> RunEventSequence {
    match RunEventSequence::new(sequence) {
        Some(sequence) => sequence,
        None => panic!("the test run event sequence must be non-zero"),
    }
}

fn run_event(instance: &AppInstanceId, run: &RunId, sequence: u64, kind: RunEventKind) -> RunEvent {
    RunEvent::new(run.clone(), instance.clone(), run_sequence(sequence), kind)
}

fn state_kind(state: RunState) -> RunEventKind {
    RunEventKind::State(state)
}

fn chunk_kind(stream: &str, payload: HostValue) -> RunEventKind {
    match RunStreamChunk::new(stream, payload) {
        Ok(chunk) => RunEventKind::StreamChunk(chunk),
        Err(error) => panic!("the test chunk must be valid: {error}"),
    }
}

fn progress_kind(tool: &str, payload: HostValue) -> RunEventKind {
    match RunToolProgress::new(tool, payload) {
        Ok(progress) => RunEventKind::ToolProgress(progress),
        Err(error) => panic!("the test tool progress must be valid: {error}"),
    }
}

fn start_test_app(fixture: &mut BridgeFixture) -> AppInstanceId {
    assert!(fixture
        .bridge
        .start_app(test_package("run.app"), Vec::new())
        .is_ok());
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    wait_for_presentation(fixture, |state| {
        state.presentation.status() == &BridgeStatus::Running(instance.clone())
    });
    instance
}

fn start_test_run(fixture: &mut BridgeFixture, instance: &AppInstanceId, command: &str) -> RunId {
    assert!(fixture
        .bridge
        .start_run(instance.clone(), command.to_owned(), HostValue::Null)
        .is_ok());
    match fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunStart { .. }))
    {
        DriverEvent::RunStart {
            instance: started_instance,
            run,
            command: started_command,
            input,
        } => {
            assert_eq!(&started_instance, instance);
            assert_eq!(started_command, command);
            assert_eq!(input, HostValue::Null);
            run
        }
        _ => panic!("expected a RunStart event"),
    }
}

fn wait_for_presentation(fixture: &mut BridgeFixture, mut ready: impl FnMut(&TestUiState) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        fixture.rune.frame(0.0);
        if ready(&fixture.rune.state) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the bridge UI presentation"
        );
        std::thread::yield_now();
    }
}

#[test]
fn snapshots_deliver_on_the_rune_ui_thread_and_coalesce_to_latest_revision() {
    let mut fixture = setup(BridgeConfig::default());
    let main_thread = thread::current().id();
    let gate = Gate::new();
    fixture.harness.backend().set_start_gate(Some(gate.clone()));

    assert!(fixture
        .bridge
        .start_app(test_package("coalesce.app"), Vec::new())
        .is_ok());
    let _started = fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::Start));

    // The UI thread frames and reads cached state while the runtime start is
    // still blocked on the gate.
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Starting
    );
    assert_eq!(fixture.rune.state.apply_calls, 1);
    assert_eq!(fixture.rune.state.apply_thread, Some(main_thread));
    assert!(fixture.rune.state.presentation.snapshot().is_none());

    gate.open();
    let (instance, seen_revision) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen_revision, 1);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Starting,
        "the background thread delivers through AppHandle but does not mutate UI state"
    );
    assert_eq!(fixture.rune.state.apply_calls, 1);

    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Running(instance.clone())
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(UiSnapshot::revision),
        Some(1)
    );
    assert_eq!(fixture.rune.state.apply_calls, 2);
    assert_eq!(fixture.rune.state.apply_thread, Some(main_thread));
    assert_eq!(fixture.rune.state.view_revision.get(), Some(1));

    fixture
        .harness
        .backend()
        .publish_revision(&instance, 2, "two");
    let (_instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 2);
    fixture
        .harness
        .backend()
        .publish_revision(&instance, 3, "three");
    let (_instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 3);

    // Revisions 2 and 3 arrived before the UI drained updates; the outbox keeps
    // only revision 3 and schedules one UI update.
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(UiSnapshot::revision),
        Some(3)
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(snapshot_text),
        Some("three")
    );
    assert_eq!(fixture.rune.state.apply_calls, 3);
    assert_eq!(fixture.rune.state.apply_thread, Some(main_thread));
    assert_eq!(fixture.rune.state.view_revision.get(), Some(3));
}

#[test]
fn stale_snapshot_revisions_are_ignored() {
    let mut fixture = setup(BridgeConfig::default());
    assert!(fixture
        .bridge
        .start_app(test_package("stale.app"), Vec::new())
        .is_ok());
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);
    let applied = fixture.rune.state.apply_calls;
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(UiSnapshot::revision),
        Some(1)
    );

    fixture
        .harness
        .backend()
        .push_wait_outcome(Ok(snapshot_for(&instance, 1, "stale")));
    fixture.harness.backend().wake_waiters();
    let (_instance, seen_after_stale) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen_after_stale, 1);
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.apply_calls, applied,
        "a stale snapshot must not schedule a UI update"
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(snapshot_text),
        Some("initial")
    );

    fixture
        .harness
        .backend()
        .publish_revision(&instance, 2, "two");
    let (_instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 2);
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(UiSnapshot::revision),
        Some(2)
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(snapshot_text),
        Some("two")
    );
}

#[test]
fn bounded_action_queue_rejects_when_full_and_drains_in_order() {
    let mut fixture = setup(BridgeConfig::new(4, 2));
    assert!(fixture
        .bridge
        .start_app(test_package("actions.app"), Vec::new())
        .is_ok());
    let (_instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);
    let queue = fixture.bridge.action_queue();
    assert_eq!(queue.capacity(), 2);

    let action_gate = Gate::new();
    fixture
        .harness
        .backend()
        .set_action_gate(Some(action_gate.clone()));

    let first = UiActionToken::for_test(11);
    let second = UiActionToken::for_test(12);
    let third = UiActionToken::for_test(13);
    let rejected = UiActionToken::for_test(14);

    // The first request is taken by the command thread and parked in the
    // gated dispatch; the bounded channel holds the next two.
    UiActionSink::submit(&queue, action_request(first));
    assert_eq!(fixture.harness.wait_for_action(), first);
    assert!(queue.try_submit(action_request(second)).is_ok());
    assert!(queue.try_submit(action_request(third)).is_ok());
    assert_eq!(
        queue.try_submit(action_request(rejected)),
        Err(BridgeSubmitError::Full)
    );

    action_gate.open();
    assert_eq!(fixture.harness.wait_for_action(), second);
    assert_eq!(fixture.harness.wait_for_action(), third);
    assert_eq!(
        fixture.harness.backend().recorded_actions(),
        vec![first, second, third]
    );
}

#[test]
fn bounded_command_queue_rejects_when_full_while_a_start_is_blocked() {
    let mut fixture = setup(BridgeConfig::new(1, 4));
    let gate = Gate::new();
    fixture.harness.backend().set_start_gate(Some(gate.clone()));
    assert!(fixture
        .bridge
        .start_app(test_package("first.app"), Vec::new())
        .is_ok());
    let _started = fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::Start));
    assert!(fixture
        .bridge
        .start_app(test_package("second.app"), Vec::new())
        .is_ok());
    assert_eq!(
        fixture
            .bridge
            .start_app(test_package("third.app"), Vec::new()),
        Err(BridgeSubmitError::Full)
    );

    gate.open();
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Running(instance)
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(UiSnapshot::revision),
        Some(1)
    );
    let diagnostics = fixture.rune.state.presentation.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].kind(), BridgeDiagnosticKind::StartRejected);
    assert!(diagnostics[0].message().contains("second.app"));
}

#[test]
fn stop_clears_state_cancels_the_watcher_and_allows_a_new_start() {
    let mut fixture = setup(BridgeConfig::default());
    assert!(fixture
        .bridge
        .start_app(test_package("first.app"), Vec::new())
        .is_ok());
    let (first_instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);
    assert!(fixture.rune.state.presentation.is_running());
    assert_eq!(fixture.harness.backend().wait_alive(), 1);

    let stop_gate = Gate::new();
    fixture
        .harness
        .backend()
        .set_stop_gate(Some(stop_gate.clone()));
    assert!(fixture.bridge.stop_app().is_ok());
    let _stopped = fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::Stop));
    assert_eq!(
        fixture.harness.backend().wait_alive(),
        0,
        "stop cancels the snapshot watcher before the runtime call"
    );
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Stopping(first_instance.clone())
    );
    assert!(fixture.rune.state.presentation.snapshot().is_none());
    assert_eq!(fixture.rune.state.view_revision.get(), None);

    let barrier = UiActionToken::for_test(21);
    assert!(fixture
        .bridge
        .action_queue()
        .try_submit(action_request(barrier))
        .is_ok());
    stop_gate.open();
    assert_eq!(fixture.harness.wait_for_action(), barrier);
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Idle
    );
    assert!(fixture.rune.state.presentation.snapshot().is_none());
    assert!(fixture.rune.state.presentation.diagnostics().is_empty());
    assert_eq!(fixture.harness.backend().wait_alive(), 0);

    assert!(fixture
        .bridge
        .start_app(test_package("second.app"), Vec::new())
        .is_ok());
    let (second_instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_ne!(second_instance, first_instance);
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Running(second_instance)
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(UiSnapshot::revision),
        Some(1)
    );
}

#[test]
fn start_failure_records_a_diagnostic_and_clears_state() {
    let mut fixture = setup(BridgeConfig::default());
    fixture
        .harness
        .backend()
        .set_start_error(Some(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            "bad package",
        )));
    assert!(fixture
        .bridge
        .start_app(test_package("broken.app"), Vec::new())
        .is_ok());
    let barrier = UiActionToken::for_test(31);
    assert!(fixture
        .bridge
        .action_queue()
        .try_submit(action_request(barrier))
        .is_ok());
    assert_eq!(fixture.harness.wait_for_action(), barrier);
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Idle
    );
    assert!(fixture.rune.state.presentation.snapshot().is_none());
    let diagnostics = fixture.rune.state.presentation.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].kind(), BridgeDiagnosticKind::StartFailed);
    assert_eq!(
        diagnostics[0].runtime_code(),
        Some(RuntimeErrorCode::InvalidArgument)
    );
    assert_eq!(diagnostics[0].message(), "bad package");

    fixture.harness.backend().set_start_error(None);
    assert!(fixture
        .bridge
        .start_app(test_package("recovered.app"), Vec::new())
        .is_ok());
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Running(instance)
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(UiSnapshot::revision),
        Some(1)
    );
}

#[test]
fn action_dispatch_errors_become_bounded_diagnostics_without_panicking() {
    let mut fixture = setup(BridgeConfig::default());
    assert!(fixture
        .bridge
        .start_app(test_package("errors.app"), Vec::new())
        .is_ok());
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);
    assert!(fixture.rune.state.presentation.is_running());

    fixture
        .harness
        .backend()
        .push_action_outcome(Err(RuntimeError::new(
            RuntimeErrorCode::UiActionRejected,
            "stale token",
        )));
    assert!(fixture
        .bridge
        .action_queue()
        .try_submit(action_request(UiActionToken::for_test(41)))
        .is_ok());
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .diagnostics()
            .first()
            .is_some_and(|diagnostic| diagnostic.kind() == BridgeDiagnosticKind::ActionFailed)
    });
    {
        let diagnostics = fixture.rune.state.presentation.diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].kind(), BridgeDiagnosticKind::ActionFailed);
        assert_eq!(
            diagnostics[0].runtime_code(),
            Some(RuntimeErrorCode::UiActionRejected)
        );
        assert_eq!(diagnostics[0].instance_id(), Some(&instance));
        assert_eq!(
            fixture
                .rune
                .state
                .presentation
                .snapshot()
                .map(UiSnapshot::revision),
            Some(1)
        );
    }

    fixture
        .harness
        .backend()
        .push_action_outcome(Err(RuntimeError::new(
            RuntimeErrorCode::UiActionFailed,
            "lua action failed",
        )));
    assert!(fixture
        .bridge
        .action_queue()
        .try_submit(action_request(UiActionToken::for_test(42)))
        .is_ok());
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.diagnostics().len() >= 2
    });
    let diagnostics = fixture.rune.state.presentation.diagnostics();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(
        diagnostics[1].runtime_code(),
        Some(RuntimeErrorCode::UiActionFailed)
    );

    let burst = MAX_BRIDGE_DIAGNOSTICS + 4;
    for index in 0..burst {
        fixture
            .harness
            .backend()
            .push_action_outcome(Err(RuntimeError::new(
                RuntimeErrorCode::UiActionFailed,
                format!("failure {index}"),
            )));
        assert!(fixture
            .bridge
            .action_queue()
            .try_submit(action_request(UiActionToken::for_test(100 + index as u64)))
            .is_ok());
    }
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .diagnostics()
            .last()
            .is_some_and(|diagnostic| diagnostic.message() == format!("failure {}", burst - 1))
    });
    let diagnostics = fixture.rune.state.presentation.diagnostics();
    let expected_last = format!("failure {}", burst - 1);
    assert_eq!(diagnostics.len(), MAX_BRIDGE_DIAGNOSTICS);
    assert_eq!(
        diagnostics.last().map(|diagnostic| diagnostic.message()),
        Some(expected_last.as_str())
    );
}

#[test]
fn action_that_commits_with_an_unchanged_revision_and_no_render_failure_settles_clean() {
    let mut fixture = setup(BridgeConfig::default());
    assert!(fixture
        .bridge
        .start_app(test_package("unchanged-ok.app"), Vec::new())
        .is_ok());
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    let token = UiActionToken::for_test(44);
    fixture
        .harness
        .backend()
        .publish_snapshot(snapshot_with_button(&instance, 2, token));
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.snapshot().map(UiSnapshot::revision) == Some(2)
    });
    let scoped_key = "freya:test.main:root";
    assert!(fixture
        .rune
        .state
        .presentation
        .presentation_state_mut()
        .claim_action_for_test(scoped_key, token));
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .presentation_state()
            .pending_action(scoped_key),
        Some(token)
    );
    assert!(fixture
        .bridge
        .action_queue()
        .try_submit(action_request(token))
        .is_ok());
    let driver = Arc::clone(&fixture.harness.driver);
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.diagnostics().is_empty()
            && driver.backend.completed_actions() >= 1
            && state
                .presentation
                .presentation_state()
                .pending_action(scoped_key)
                .is_none()
    });
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .snapshot()
            .map(UiSnapshot::revision),
        Some(2),
        "a clean unchanged-revision settlement must not alter the snapshot"
    );
    assert!(
        fixture.rune.state.presentation.diagnostics().is_empty(),
        "an unchanged revision with no render failure must not emit a diagnostic"
    );
}

#[test]
fn action_render_failure_emits_bounded_diagnostic_and_releases_the_pending_guard() {
    let mut fixture = setup(BridgeConfig::default());
    assert!(fixture
        .bridge
        .start_app(test_package("render-fail.app"), Vec::new())
        .is_ok());
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    let token = UiActionToken::for_test(45);
    fixture
        .harness
        .backend()
        .publish_snapshot(snapshot_with_button(&instance, 2, token));
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.snapshot().map(UiSnapshot::revision) == Some(2)
    });
    let scoped_key = "freya:test.main:root";
    assert!(fixture
        .rune
        .state
        .presentation
        .presentation_state_mut()
        .claim_action_for_test(scoped_key, token));
    let failure = UiRenderFailure::for_test(
        UiContributionId::from("test.main"),
        UiRenderGeneration::for_test(1),
        RuntimeError::new(
            RuntimeErrorCode::UiTreeInvalid,
            "the replacement tree is invalid",
        ),
    );
    fixture
        .harness
        .backend()
        .set_render_failures(&instance, vec![failure]);
    assert!(fixture
        .bridge
        .action_queue()
        .try_submit(action_request(token))
        .is_ok());
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .diagnostics()
            .first()
            .is_some_and(|diagnostic| diagnostic.kind() == BridgeDiagnosticKind::ActionFailed)
    });
    let diagnostics = fixture.rune.state.presentation.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].kind(), BridgeDiagnosticKind::ActionFailed);
    assert_eq!(
        diagnostics[0].runtime_code(),
        Some(RuntimeErrorCode::UiTreeInvalid)
    );
    assert_eq!(diagnostics[0].instance_id(), Some(&instance));
    assert!(
        diagnostics[0].message().contains("rendering view")
            && diagnostics[0].message().contains("invalid"),
        "the render failure diagnostic must preserve the view error: {}",
        diagnostics[0].message()
    );
    assert!(
        fixture
            .rune
            .state
            .presentation
            .presentation_state()
            .pending_action(scoped_key)
            .is_none(),
        "a failed action settlement must release the pending control guard"
    );
}

#[test]
fn instance_stop_while_watching_clears_state_and_records_a_snapshot_diagnostic() {
    let mut fixture = setup(BridgeConfig::default());
    assert!(fixture
        .bridge
        .start_app(test_package("external.app"), Vec::new())
        .is_ok());
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);
    assert_eq!(fixture.harness.backend().wait_alive(), 1);

    fixture.harness.backend().stop_externally(&instance);
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.status() == &BridgeStatus::Idle
            && state.presentation.snapshot().is_none()
    });
    assert_eq!(fixture.harness.backend().wait_alive(), 0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Idle
    );
    assert!(fixture.rune.state.presentation.snapshot().is_none());
    let diagnostics = fixture.rune.state.presentation.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].kind(), BridgeDiagnosticKind::SnapshotFailed);
    assert_eq!(
        diagnostics[0].runtime_code(),
        Some(RuntimeErrorCode::InstanceStopped)
    );
    assert_eq!(diagnostics[0].instance_id(), Some(&instance));
}

#[test]
fn shutdown_abandons_blocked_work_closes_submissions_and_clears_presentation() {
    let mut fixture = setup(BridgeConfig::default());
    let gate = Gate::new();
    fixture.harness.backend().set_start_gate(Some(gate.clone()));
    assert!(fixture
        .bridge
        .start_app(test_package("blocked.app"), Vec::new())
        .is_ok());
    let _started = fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::Start));
    assert_eq!(gate.live_waits(), 1);
    let queue = fixture.bridge.action_queue();

    fixture.bridge.shutdown();
    assert_eq!(
        gate.live_waits(),
        0,
        "shutdown drops the pending operation future"
    );
    assert_eq!(
        fixture
            .bridge
            .start_app(test_package("after.app"), Vec::new()),
        Err(BridgeSubmitError::Closed)
    );
    assert_eq!(fixture.bridge.stop_app(), Err(BridgeSubmitError::Closed));
    assert_eq!(
        queue.try_submit(action_request(UiActionToken::for_test(61))),
        Err(BridgeSubmitError::Closed)
    );

    fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Idle
    );
    assert!(fixture.rune.state.presentation.snapshot().is_none());
}

#[test]
fn dropping_the_bridge_shuts_down_the_command_thread() {
    let gate = Gate::new();
    let BridgeFixture {
        bridge,
        harness,
        mut rune,
    } = setup(BridgeConfig::default());
    harness.backend().set_start_gate(Some(gate.clone()));
    assert!(bridge
        .start_app(test_package("dropped.app"), Vec::new())
        .is_ok());
    let _started = harness.wait_for(|event| matches!(event, DriverEvent::Start));
    assert_eq!(gate.live_waits(), 1);
    let queue = bridge.action_queue();

    drop(bridge);
    assert_eq!(gate.live_waits(), 0);
    assert_eq!(
        queue.try_submit(action_request(UiActionToken::for_test(71))),
        Err(BridgeSubmitError::Closed)
    );
    rune.frame(0.0);
    assert_eq!(rune.state.presentation.status(), &BridgeStatus::Idle);
    assert!(rune.state.presentation.snapshot().is_none());
}

#[test]
fn pending_actions_from_a_stale_revision_are_dropped_when_a_newer_snapshot_arrives() {
    let mut fixture = setup(BridgeConfig::new(4, 4));
    assert!(fixture
        .bridge
        .start_app(test_package("stale.pending.app"), Vec::new())
        .is_ok());
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);

    let queue = fixture.bridge.action_queue();
    let action_gate = Gate::new();
    fixture
        .harness
        .backend()
        .set_action_gate(Some(action_gate.clone()));
    let in_flight = UiActionToken::for_test(201);
    assert!(queue.try_submit(action_request(in_flight)).is_ok());
    assert_eq!(fixture.harness.wait_for_action(), in_flight);
    let stale_pending = UiActionToken::for_test(202);
    assert!(queue.try_submit(action_request(stale_pending)).is_ok());
    assert_eq!(queue.pending_len(), 1);

    fixture
        .harness
        .backend()
        .publish_revision(&instance, 2, "two");
    action_gate.open();
    loop {
        let (_instance, seen) = fixture.harness.wait_for_wait_armed();
        if seen == 2 {
            break;
        }
    }
    assert_eq!(
        queue.pending_len(),
        0,
        "a newer snapshot revision discards queued actions stamped with the previous revision"
    );

    let current = UiActionToken::for_test(203);
    assert!(queue.try_submit(action_request(current)).is_ok());
    assert_eq!(fixture.harness.wait_for_action(), current);
    assert_eq!(
        fixture.harness.backend().recorded_actions(),
        vec![in_flight, current],
        "the stale queued action must never reach the runtime driver"
    );
}

#[test]
fn stopping_the_app_discards_pending_actions_before_they_dispatch() {
    let mut fixture = setup(BridgeConfig::new(4, 4));
    assert!(fixture
        .bridge
        .start_app(test_package("stop.pending.app"), Vec::new())
        .is_ok());
    let (_instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);

    let queue = fixture.bridge.action_queue();
    let action_gate = Gate::new();
    fixture
        .harness
        .backend()
        .set_action_gate(Some(action_gate.clone()));
    let in_flight = UiActionToken::for_test(301);
    assert!(queue.try_submit(action_request(in_flight)).is_ok());
    assert_eq!(fixture.harness.wait_for_action(), in_flight);
    let stale_pending = UiActionToken::for_test(302);
    assert!(queue.try_submit(action_request(stale_pending)).is_ok());
    assert_eq!(queue.pending_len(), 1);

    assert!(fixture.bridge.stop_app().is_ok());
    action_gate.open();
    let _stopped = fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::Stop));
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.status() == &BridgeStatus::Idle
            && state.presentation.snapshot().is_none()
    });
    assert_eq!(queue.pending_len(), 0);
    assert_eq!(
        fixture.harness.backend().recorded_actions(),
        vec![in_flight],
        "stop must discard queued actions from the stopped instance"
    );
}

#[test]
fn clearing_the_action_queue_discards_only_pending_requests() {
    let mut fixture = setup(BridgeConfig::new(4, 1));
    assert!(fixture
        .bridge
        .start_app(test_package("clear.pending.app"), Vec::new())
        .is_ok());
    let (_instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);

    let queue = fixture.bridge.action_queue();
    let action_gate = Gate::new();
    fixture
        .harness
        .backend()
        .set_action_gate(Some(action_gate.clone()));
    let in_flight = UiActionToken::for_test(401);
    assert!(queue.try_submit(action_request(in_flight)).is_ok());
    assert_eq!(fixture.harness.wait_for_action(), in_flight);
    let cleared = UiActionToken::for_test(402);
    assert!(queue.try_submit(action_request(cleared)).is_ok());
    assert_eq!(queue.pending_len(), 1);

    queue.clear();
    assert_eq!(queue.pending_len(), 0);
    let current = UiActionToken::for_test(403);
    assert!(queue.try_submit(action_request(current)).is_ok());
    assert_eq!(
        queue.try_submit(action_request(UiActionToken::for_test(404))),
        Err(BridgeSubmitError::Full),
        "clearing pending requests frees the bounded capacity"
    );

    action_gate.open();
    assert_eq!(fixture.harness.wait_for_action(), current);
    assert_eq!(
        fixture.harness.backend().recorded_actions(),
        vec![in_flight, current],
        "a cleared request must never reach the runtime driver"
    );
    assert_eq!(queue.pending_len(), 0);
}

#[test]
fn external_instance_stop_discards_pending_actions_and_records_its_diagnostic() {
    let mut fixture = setup(BridgeConfig::new(4, 4));
    assert!(fixture
        .bridge
        .start_app(test_package("external.pending.app"), Vec::new())
        .is_ok());
    let (instance, seen) = fixture.harness.wait_for_wait_armed();
    assert_eq!(seen, 1);
    fixture.rune.frame(0.0);

    let queue = fixture.bridge.action_queue();
    let action_gate = Gate::new();
    fixture
        .harness
        .backend()
        .set_action_gate(Some(action_gate.clone()));
    let in_flight = UiActionToken::for_test(501);
    assert!(queue.try_submit(action_request(in_flight)).is_ok());
    assert_eq!(fixture.harness.wait_for_action(), in_flight);
    let stale_pending = UiActionToken::for_test(502);
    assert!(queue.try_submit(action_request(stale_pending)).is_ok());
    assert_eq!(queue.pending_len(), 1);

    fixture.harness.backend().stop_externally(&instance);
    action_gate.open();
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.status() == &BridgeStatus::Idle
            && state.presentation.snapshot().is_none()
            && state.presentation.diagnostics().iter().any(|diagnostic| {
                matches!(
                    diagnostic.kind(),
                    BridgeDiagnosticKind::SnapshotFailed | BridgeDiagnosticKind::ActionFailed
                ) && diagnostic.runtime_code() == Some(RuntimeErrorCode::InstanceStopped)
            })
    });
    assert_eq!(queue.pending_len(), 0);
    assert_eq!(
        fixture.harness.backend().recorded_actions(),
        vec![in_flight],
        "an instance stop must discard queued requests from the stopped snapshot"
    );
}

#[test]
fn pending_interactions_deliver_to_the_ui_and_resolution_commands_reach_the_driver() {
    let mut fixture = setup(BridgeConfig::default());
    assert!(fixture
        .bridge
        .start_app(test_package("approval.app"), Vec::new())
        .is_ok());
    let (instance, _seen) = fixture.harness.wait_for_wait_armed();
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.status() == &BridgeStatus::Running(instance.clone())
    });

    let pending = PendingInteraction::for_test(&instance, 3, 91, "Approve action", None);
    fixture
        .harness
        .backend()
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            1,
            vec![pending],
        ));
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.interaction_revision() == 1
            && state.presentation.pending_interactions().len() == 1
            && state
                .presentation
                .active_interaction()
                .is_some_and(|pending| pending.token() == InteractionToken::for_test(91))
    });

    assert!(fixture
        .bridge
        .resolve_interaction(
            instance.clone(),
            InteractionToken::for_test(91),
            ApprovalDecision::Approve
        )
        .is_ok());
    let deadline = Instant::now() + Duration::from_secs(10);
    while fixture.harness.backend().interaction_responses()
        != vec![(InteractionToken::for_test(91), ApprovalDecision::Approve)]
    {
        assert!(
            Instant::now() < deadline,
            "the resolution command did not reach the driver"
        );
        std::thread::yield_now();
    }

    fixture
        .harness
        .backend()
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            2,
            Vec::new(),
        ));
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.interaction_revision() == 2
            && state.presentation.pending_interactions().is_empty()
    });

    fixture
        .harness
        .backend()
        .set_interaction_error(Some(RuntimeError::new(
            RuntimeErrorCode::InteractionRejected,
            "token is no longer pending",
        )));
    assert!(fixture
        .bridge
        .resolve_interaction(
            instance.clone(),
            InteractionToken::for_test(91),
            ApprovalDecision::Deny
        )
        .is_ok());
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .diagnostics()
            .last()
            .is_some_and(|diagnostic| {
                diagnostic.kind() == BridgeDiagnosticKind::InteractionFailed
                    && diagnostic.runtime_code() == Some(RuntimeErrorCode::InteractionRejected)
            })
    });
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Running(instance),
        "a rejected answer must not stop the active app"
    );
    fixture.bridge.shutdown();
}

#[test]
fn run_start_steer_and_cancel_commands_are_fenced_and_forwarded() {
    let mut fixture = setup(BridgeConfig::default());
    let instance = start_test_app(&mut fixture);
    let run = start_test_run(&mut fixture, &instance, "chat");
    match fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunWait { .. }))
    {
        DriverEvent::RunWait {
            run: waiting_run,
            since,
        } => {
            assert_eq!(waiting_run, run);
            assert_eq!(since, RunEventSequence::FIRST);
        }
        _ => panic!("expected a RunWait event"),
    }

    assert!(fixture
        .bridge
        .steer_run(
            instance.clone(),
            run.clone(),
            HostValue::String("focus on tests".to_owned()),
        )
        .is_ok());
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunSteer { .. }));
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .run()
            .and_then(|run| run.last_steer_sequence())
            == Some(RunInputSequence::FIRST)
    });
    let requests = fixture.harness.backend().run_steer_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].run_id(), &run);
    assert_eq!(
        requests[0].input(),
        &HostValue::String("focus on tests".to_owned())
    );

    // A stale run target is ignored without reaching the driver.
    let foreign_run = RunId::for_test(99);
    assert!(fixture
        .bridge
        .steer_run(
            instance.clone(),
            foreign_run.clone(),
            HostValue::String("stale".to_owned()),
        )
        .is_ok());
    assert!(fixture
        .bridge
        .cancel_run(instance.clone(), foreign_run.clone())
        .is_ok());
    assert!(fixture
        .bridge
        .steer_run(
            instance.clone(),
            run.clone(),
            HostValue::String("second".to_owned()),
        )
        .is_ok());
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunSteer { .. }));
    let requests = fixture.harness.backend().run_steer_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].input(), &HostValue::String("second".to_owned()));
    assert!(fixture.harness.backend().run_cancel_requests().is_empty());
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .run()
            .and_then(|run| run.last_steer_sequence())
            == Some(match RunInputSequence::FIRST.next() {
                Some(sequence) => sequence,
                None => panic!("sequence two must exist"),
            })
    });

    assert!(fixture
        .bridge
        .cancel_run(instance.clone(), run.clone())
        .is_ok());
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunCancel(_)));
    assert_eq!(
        fixture.harness.backend().run_cancel_requests(),
        vec![run.clone()]
    );

    // A runtime steer rejection becomes a bounded diagnostic and keeps the
    // active run untouched.
    fixture
        .harness
        .backend()
        .set_run_steer_error(Some(RuntimeError::new(
            RuntimeErrorCode::RunInputRejected,
            "the steer input queue is full",
        )));
    assert!(fixture
        .bridge
        .steer_run(
            instance.clone(),
            run.clone(),
            HostValue::String("rejected".to_owned()),
        )
        .is_ok());
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .diagnostics()
            .last()
            .is_some_and(|diagnostic| {
                diagnostic.kind() == BridgeDiagnosticKind::RunSteerFailed
                    && diagnostic.runtime_code() == Some(RuntimeErrorCode::RunInputRejected)
            })
    });
    assert_eq!(
        fixture.rune.state.presentation.status(),
        &BridgeStatus::Running(instance)
    );
    fixture.bridge.shutdown();
}

#[test]
fn ordered_run_events_stream_chunks_tool_progress_lag_lag_and_close_reach_the_ui() {
    let mut fixture = setup(BridgeConfig::default());
    let main_thread = thread::current().id();
    let instance = start_test_app(&mut fixture);
    let run = start_test_run(&mut fixture, &instance, "run");
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunWait { .. }));

    let backend = fixture.harness.backend();
    backend.publish_run_event(
        &run,
        run_event(&instance, &run, 1, state_kind(RunState::Running)),
    );
    backend.publish_run_event(
        &run,
        run_event(
            &instance,
            &run,
            2,
            chunk_kind("output", HostValue::String("hel".to_owned())),
        ),
    );
    backend.publish_run_event(
        &run,
        run_event(
            &instance,
            &run,
            3,
            chunk_kind("output", HostValue::String("lo".to_owned())),
        ),
    );
    backend.publish_run_event(
        &run,
        run_event(
            &instance,
            &run,
            4,
            progress_kind("search", HostValue::String("indexed".to_owned())),
        ),
    );
    backend.publish_run_outcome(
        &run,
        Ok(RunEventStreamOutcome::Lagged {
            skipped: 2,
            resume_from: run_sequence(7),
        }),
    );
    backend.publish_run_event(
        &run,
        run_event(&instance, &run, 7, state_kind(RunState::Completed)),
    );
    backend.publish_run_outcome(&run, Ok(RunEventStreamOutcome::Closed));
    backend.complete_run(&run, Ok(()));

    wait_for_presentation(&mut fixture, |state| {
        state.presentation.run().is_some_and(|run| {
            run.is_closed()
                && run.state() == RunState::Completed
                && run.events().len() == 5
                && run.lagged_sequences() == 2
        })
    });
    let state = &fixture.rune.state;
    let run_presentation = match state.presentation.run() {
        Some(run) => run,
        None => panic!("the active run presentation must be available"),
    };
    assert_eq!(run_presentation.instance_id(), &instance);
    assert_eq!(run_presentation.run_id(), &run);
    assert_eq!(run_presentation.stream_text(), "hello");
    let labels = run_presentation
        .events()
        .iter()
        .map(|event| event.label())
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        vec![
            "state: running".to_owned(),
            "stream output: hel".to_owned(),
            "stream output: lo".to_owned(),
            "tool search: indexed".to_owned(),
            "state: completed".to_owned(),
        ]
    );
    let sequences = run_presentation
        .events()
        .iter()
        .map(|event| event.sequence().get())
        .collect::<Vec<_>>();
    assert_eq!(sequences, vec![1, 2, 3, 4, 7]);
    assert!(state.presentation.diagnostics().iter().any(|diagnostic| {
        diagnostic.kind() == BridgeDiagnosticKind::RunEventLagged
            && diagnostic.message().contains('2')
    }));
    assert_eq!(state.apply_thread, Some(main_thread));
    assert_eq!(fixture.harness.backend().run_completion_alive(), 0);
    fixture.bridge.shutdown();
}

#[test]
fn bounded_run_event_window_and_stream_text_retain_the_newest_values() {
    let mut fixture = setup(BridgeConfig::default());
    let instance = start_test_app(&mut fixture);
    let run = start_test_run(&mut fixture, &instance, "stream");
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunWait { .. }));

    let total_events = MAX_RUN_PRESENTED_EVENTS + 4;
    let chunk = "0123456789abcdefghijklmnopqrstuvwxyz";
    for index in 0..total_events {
        fixture.harness.backend().publish_run_event(
            &run,
            run_event(
                &instance,
                &run,
                index as u64 + 1,
                chunk_kind("output", HostValue::String(chunk.repeat(4))),
            ),
        );
    }
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .run()
            .is_some_and(|run| run.events().len() == MAX_RUN_PRESENTED_EVENTS)
    });
    let run_presentation = match fixture.rune.state.presentation.run() {
        Some(run) => run,
        None => panic!("the active run presentation must be available"),
    };
    let events = run_presentation.events();
    assert_eq!(events.len(), MAX_RUN_PRESENTED_EVENTS);
    assert_eq!(events.first().map(|event| event.sequence().get()), Some(5));
    assert_eq!(
        events.last().map(|event| event.sequence().get()),
        Some(total_events as u64)
    );
    assert!(run_presentation.stream_text().len() <= MAX_RUN_STREAM_TEXT_BYTES);
    assert!(run_presentation.stream_text().ends_with("stuvwxyz"));
    fixture.bridge.shutdown();
}

#[test]
fn stale_run_events_and_completion_failures_are_fenced_and_diagnosed() {
    let mut fixture = setup(BridgeConfig::default());
    let instance = start_test_app(&mut fixture);
    let run = start_test_run(&mut fixture, &instance, "run");
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunWait { .. }));

    let other_instance = AppInstanceId::for_test(99);
    let other_run = RunId::for_test(99);
    // Stale events for another run or instance and an old sequence are ignored.
    fixture.harness.backend().publish_run_event(
        &run,
        run_event(&other_instance, &run, 1, state_kind(RunState::Running)),
    );
    fixture.harness.backend().publish_run_event(
        &run,
        run_event(&instance, &other_run, 1, state_kind(RunState::Running)),
    );
    fixture.harness.backend().publish_run_event(
        &run,
        run_event(&instance, &run, 1, state_kind(RunState::Running)),
    );
    fixture.harness.backend().publish_run_event(
        &run,
        run_event(&instance, &run, 1, state_kind(RunState::Running)),
    );
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .run()
            .is_some_and(|run| run.events().len() == 1)
    });
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .run()
            .map(|run| run.events().len()),
        Some(1),
        "only the matching in-order event may be retained"
    );

    fixture.harness.backend().complete_run(
        &run,
        Err(RuntimeError::new(
            RuntimeErrorCode::LuaFailed,
            "the run failed",
        )),
    );
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.run().is_some_and(|run| {
            run.state() == RunState::Failed
                && state
                    .presentation
                    .diagnostics()
                    .last()
                    .is_some_and(|diagnostic| {
                        diagnostic.kind() == BridgeDiagnosticKind::RunFailed
                            && diagnostic.runtime_code() == Some(RuntimeErrorCode::LuaFailed)
                    })
        })
    });
    fixture.bridge.shutdown();
}

#[test]
fn run_event_stream_failure_and_new_run_replacement_clear_stale_state() {
    let mut fixture = setup(BridgeConfig::default());
    let instance = start_test_app(&mut fixture);
    let first_run = start_test_run(&mut fixture, &instance, "first");
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunWait { .. }));

    fixture.harness.backend().publish_run_event(
        &first_run,
        run_event(&instance, &first_run, 1, state_kind(RunState::Running)),
    );
    fixture.harness.backend().publish_run_outcome(
        &first_run,
        Err(RuntimeError::new(
            RuntimeErrorCode::RunNotFound,
            "the run stream was evicted",
        )),
    );
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.run().is_some_and(|run| run.is_closed())
            && state
                .presentation
                .diagnostics()
                .last()
                .is_some_and(|diagnostic| {
                    diagnostic.kind() == BridgeDiagnosticKind::RunEventFailed
                        && diagnostic.runtime_code() == Some(RuntimeErrorCode::RunNotFound)
                })
    });

    // A new run may replace the terminal presentation and clears old events.
    fixture.harness.backend().complete_run(&first_run, Ok(()));
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .run()
            .is_some_and(|run| run.state() == RunState::Completed)
    });
    let second_run = start_test_run(&mut fixture, &instance, "second");
    assert_ne!(second_run, first_run);
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .run()
            .is_some_and(|run| run.run_id() == &second_run && run.events().is_empty())
    });
    fixture.bridge.shutdown();
}

#[test]
fn run_start_rejections_invalid_bounds_and_start_failure_are_diagnostics() {
    let mut fixture = setup(BridgeConfig::default());
    let instance = start_test_app(&mut fixture);

    fixture
        .harness
        .backend()
        .set_run_start_error(Some(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            "the command does not exist",
        )));
    assert!(fixture
        .bridge
        .start_run(instance.clone(), "missing".to_owned(), HostValue::Null)
        .is_ok());
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .diagnostics()
            .last()
            .is_some_and(|diagnostic| {
                diagnostic.kind() == BridgeDiagnosticKind::RunStartFailed
                    && diagnostic.runtime_code() == Some(RuntimeErrorCode::InvalidArgument)
            })
    });
    assert!(fixture.rune.state.presentation.run().is_none());

    fixture.harness.backend().set_run_start_error(None);
    assert!(fixture
        .bridge
        .start_run(instance.clone(), String::new(), HostValue::Null)
        .is_ok());
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .diagnostics()
            .last()
            .is_some_and(|diagnostic| diagnostic.kind() == BridgeDiagnosticKind::RunRejected)
    });
    assert!(fixture.harness.backend().run_start_requests().is_empty());

    let oversized = "x".repeat(crate::MAX_RUN_INPUT_STRING_BYTES + 1);
    assert!(fixture
        .bridge
        .start_run(
            instance.clone(),
            "run".to_owned(),
            HostValue::String(oversized)
        )
        .is_ok());
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .diagnostics()
            .last()
            .is_some_and(|diagnostic| diagnostic.kind() == BridgeDiagnosticKind::RunRejected)
    });
    assert!(fixture.harness.backend().run_start_requests().is_empty());

    let run = start_test_run(&mut fixture, &instance, "run");
    assert!(fixture
        .bridge
        .start_run(instance.clone(), "again".to_owned(), HostValue::Null)
        .is_ok());
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .diagnostics()
            .last()
            .is_some_and(|diagnostic| diagnostic.kind() == BridgeDiagnosticKind::RunRejected)
    });
    assert_eq!(fixture.harness.backend().run_start_requests().len(), 1);
    assert_eq!(
        fixture
            .rune
            .state
            .presentation
            .run()
            .map(|run| run.run_id().clone()),
        Some(run)
    );
    fixture.bridge.shutdown();
}

#[test]
fn stop_and_shutdown_clear_run_presentation_and_drop_in_flight_run_futures() {
    let mut fixture = setup(BridgeConfig::default());
    let instance = start_test_app(&mut fixture);
    let run = start_test_run(&mut fixture, &instance, "run");
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunWait { .. }));
    fixture.harness.backend().publish_run_event(
        &run,
        run_event(&instance, &run, 1, state_kind(RunState::Running)),
    );
    wait_for_presentation(&mut fixture, |state| {
        state
            .presentation
            .run()
            .is_some_and(|run| run.events().len() == 1)
    });
    assert_eq!(fixture.harness.backend().run_wait_alive(), 1);
    assert_eq!(fixture.harness.backend().run_completion_alive(), 1);

    let stop_gate = Gate::new();
    fixture
        .harness
        .backend()
        .set_stop_gate(Some(stop_gate.clone()));
    assert!(fixture.bridge.stop_app().is_ok());
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::Stop));
    assert_eq!(
        fixture.harness.backend().run_wait_alive(),
        0,
        "stop drops the run event wait future"
    );
    assert_eq!(
        fixture.harness.backend().run_completion_alive(),
        0,
        "stop drops the run completion future and cancels the run"
    );
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.status() == &BridgeStatus::Stopping(instance.clone())
            && state.presentation.run().is_none()
    });
    stop_gate.open();
    wait_for_presentation(&mut fixture, |state| {
        state.presentation.status() == &BridgeStatus::Idle && state.presentation.run().is_none()
    });

    let second_instance = start_test_app(&mut fixture);
    let second_run = start_test_run(&mut fixture, &second_instance, "second");
    fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::RunWait { .. }));
    assert_eq!(fixture.harness.backend().run_wait_alive(), 1);
    assert_eq!(fixture.harness.backend().run_completion_alive(), 1);
    fixture.bridge.shutdown();
    assert_eq!(fixture.harness.backend().run_wait_alive(), 0);
    assert_eq!(fixture.harness.backend().run_completion_alive(), 0);
    let _ = second_run;
}

#[test]
fn accepted_run_draft_consumption_preserves_new_typing_after_the_submitted_prefix() {
    let mut unchanged = TextEdit::new("chat");
    super::consume_submitted_draft(&mut unchanged, "chat");
    assert_eq!(unchanged.text, "");
    assert_eq!(unchanged.range(), (0, 0));

    let mut appended = TextEdit::new("chat more");
    appended.set_selection(9, 9);
    super::consume_submitted_draft(&mut appended, "chat");
    assert_eq!(
        appended.text, " more",
        "new typing after the submitted draft must be preserved"
    );
    assert_eq!(appended.range(), (5, 5));

    let mut replaced = TextEdit::new("different");
    super::consume_submitted_draft(&mut replaced, "chat");
    assert_eq!(
        replaced.text, "different",
        "new text that replaced the submitted draft must not be cleared"
    );
}

#[test]
fn run_command_submission_reports_full_and_closed_queue_errors() {
    let mut fixture = setup(BridgeConfig::new(1, 4));
    let gate = Gate::new();
    fixture.harness.backend().set_start_gate(Some(gate.clone()));
    assert!(fixture
        .bridge
        .start_app(test_package("first.app"), Vec::new())
        .is_ok());
    let _started = fixture
        .harness
        .wait_for(|event| matches!(event, DriverEvent::Start));
    let instance = AppInstanceId::for_test(1);
    let run = RunId::for_test(1);
    assert!(fixture
        .bridge
        .start_run(instance.clone(), "run".to_owned(), HostValue::Null)
        .is_ok());
    assert_eq!(
        fixture
            .bridge
            .steer_run(instance.clone(), run.clone(), HostValue::Null),
        Err(BridgeSubmitError::Full)
    );
    assert_eq!(
        fixture.bridge.cancel_run(instance, run),
        Err(BridgeSubmitError::Full)
    );
    gate.open();
    fixture.bridge.shutdown();
    assert_eq!(
        fixture.bridge.start_run(
            AppInstanceId::for_test(1),
            "run".to_owned(),
            HostValue::Null
        ),
        Err(BridgeSubmitError::Closed)
    );
}
