//! Headless tests for the trusted Rune shell, slot composition and bridge integration.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use freya_runtime::{
    AppInstanceId, ApprovalDecision, HostValue, InteractionRequestId, InteractionResolution,
    InteractionResponse, InteractionToken, LuaPackage, PackageSource, PendingInteraction,
    PendingInteractionSnapshot, RunEvent, RunEventKind, RunEventSequence, RunEventStreamOutcome,
    RunId, RunState, RunSteerReceipt, RunSteerRequest, RunStreamChunk, RunToolProgress,
    RuntimeError, RuntimeErrorCode, UiActionRequest, UiActionToken, UiAsset, UiAssetId,
    UiAssetPixels, UiContributionId, UiKey, UiNode, UiOption, UiSlot, UiSnapshot, UiStyle, UiTree,
    UiViewSnapshot,
};
use rune::a11y::{Node as A11yNode, Role as A11yRole, Toggled};
use rune::{tok, ElementInfo, Env, Ime, Key, KeyEvent, Mods, Runtime as RuneRuntime};

use super::{RuneShell, ShellApp, ShellConfig, ShellController, ShellRequestError, ShellState};
use crate::bridge::{
    BridgeConfig, BridgeDiagnosticKind, BridgeDriver, BridgeFuture, BridgePresentation,
    BridgeStartedRun, BridgeStatus, BridgeSubmitError,
};
use crate::presentation::UiAppearance;

const MAIN_TEXT_KEY: &str = "freya:test.app:text";
const MAIN_BUTTON_KEY: &str = "freya:test.app:send";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
struct GateInner {
    open: bool,
    wakers: Vec<Waker>,
}

#[derive(Clone, Default)]
struct Gate {
    inner: Arc<Mutex<GateInner>>,
}

impl Gate {
    fn open(&self) {
        let wakers = {
            let mut inner = lock(&self.inner);
            inner.open = true;
            std::mem::take(&mut inner.wakers)
        };
        for waker in wakers {
            waker.wake();
        }
    }

    fn wait(&self) -> GateFuture {
        GateFuture { gate: self.clone() }
    }
}

struct GateFuture {
    gate: Gate,
}

impl Future for GateFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut inner = lock(&self.gate.inner);
        if inner.open {
            Poll::Ready(())
        } else {
            inner.wakers.push(cx.waker().clone());
            Poll::Pending
        }
    }
}

struct FakeInstance {
    snapshot: UiSnapshot,
    stopped: bool,
}

struct BackendState {
    instances: BTreeMap<AppInstanceId, FakeInstance>,
    waiters: Vec<(AppInstanceId, Waker)>,
    interactions: BTreeMap<AppInstanceId, PendingInteractionSnapshot>,
    interaction_waiters: Vec<(AppInstanceId, Waker)>,
    interaction_responses: Vec<(InteractionToken, ApprovalDecision)>,
    interaction_error: Option<RuntimeError>,
    start_requests: Vec<String>,
    stop_requests: Vec<AppInstanceId>,
    action_requests: Vec<UiActionRequest>,
    action_error: Option<RuntimeError>,
    start_error: Option<RuntimeError>,
    stop_error: Option<RuntimeError>,
    start_gate: Option<Gate>,
    stop_gate: Option<Gate>,
    action_gate: Option<Gate>,
    next_instance: u64,
    run_starts: Vec<(AppInstanceId, String, HostValue)>,
    run_steers: Vec<RunSteerRequest>,
    run_cancels: Vec<RunId>,
    run_start_error: Option<RuntimeError>,
    run_steer_error: Option<RuntimeError>,
    run_streams: BTreeMap<RunId, VecDeque<Result<RunEventStreamOutcome, RuntimeError>>>,
    run_stream_waiters: Vec<(RunId, Waker)>,
    next_run: u64,
    next_steer_sequence: BTreeMap<RunId, u64>,
}

impl Default for BackendState {
    fn default() -> Self {
        Self {
            instances: BTreeMap::new(),
            waiters: Vec::new(),
            interactions: BTreeMap::new(),
            interaction_waiters: Vec::new(),
            interaction_responses: Vec::new(),
            interaction_error: None,
            start_requests: Vec::new(),
            stop_requests: Vec::new(),
            action_requests: Vec::new(),
            action_error: None,
            start_error: None,
            stop_error: None,
            start_gate: None,
            stop_gate: None,
            action_gate: None,
            next_instance: 1,
            run_starts: Vec::new(),
            run_steers: Vec::new(),
            run_cancels: Vec::new(),
            run_start_error: None,
            run_steer_error: None,
            run_streams: BTreeMap::new(),
            run_stream_waiters: Vec::new(),
            next_run: 1,
            next_steer_sequence: BTreeMap::new(),
        }
    }
}

#[derive(Default)]
struct TestBackend {
    state: Mutex<BackendState>,
}

impl TestBackend {
    fn set_start_gate(&self, gate: Option<Gate>) {
        lock(&self.state).start_gate = gate;
    }

    fn set_stop_gate(&self, gate: Option<Gate>) {
        lock(&self.state).stop_gate = gate;
    }

    fn set_start_error(&self, error: Option<RuntimeError>) {
        lock(&self.state).start_error = error;
    }

    fn set_action_error(&self, error: Option<RuntimeError>) {
        lock(&self.state).action_error = error;
    }

    fn set_action_gate(&self, gate: Option<Gate>) {
        lock(&self.state).action_gate = gate;
    }

    fn set_interaction_error(&self, error: Option<RuntimeError>) {
        lock(&self.state).interaction_error = error;
    }

    fn set_run_start_error(&self, error: Option<RuntimeError>) {
        lock(&self.state).run_start_error = error;
    }

    fn set_run_steer_error(&self, error: Option<RuntimeError>) {
        lock(&self.state).run_steer_error = error;
    }

    fn run_starts(&self) -> Vec<(AppInstanceId, String, HostValue)> {
        lock(&self.state).run_starts.clone()
    }

    fn run_steers(&self) -> Vec<RunSteerRequest> {
        lock(&self.state).run_steers.clone()
    }

    fn run_cancels(&self) -> Vec<RunId> {
        lock(&self.state).run_cancels.clone()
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
        state.run_starts.push((instance, command, input));
        let _previous = state.run_streams.entry(run_id.clone()).or_default();
        Ok(run_id)
    }

    fn steer_run(&self, request: RunSteerRequest) -> Result<RunSteerReceipt, RuntimeError> {
        let mut state = lock(&self.state);
        state.run_steers.push(request.clone());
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
        lock(&self.state).run_cancels.push(run.clone());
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

    fn interaction_responses(&self) -> Vec<(InteractionToken, ApprovalDecision)> {
        lock(&self.state).interaction_responses.clone()
    }

    fn start_requests(&self) -> Vec<String> {
        lock(&self.state).start_requests.clone()
    }

    fn stop_requests(&self) -> Vec<AppInstanceId> {
        lock(&self.state).stop_requests.clone()
    }

    fn actions(&self) -> Vec<UiActionToken> {
        lock(&self.state)
            .action_requests
            .iter()
            .map(UiActionRequest::token)
            .collect()
    }

    fn action_requests(&self) -> Vec<UiActionRequest> {
        lock(&self.state).action_requests.clone()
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

    fn complete_start(&self) -> Result<AppInstanceId, RuntimeError> {
        let mut state = lock(&self.state);
        if let Some(error) = state.start_error.clone() {
            return Err(error);
        }
        let sequence = state.next_instance;
        state.next_instance += 1;
        let instance = AppInstanceId::for_test(sequence);
        let snapshot = start_snapshot(&instance);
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

    fn poll_wait(
        &self,
        instance: &AppInstanceId,
        seen_revision: u64,
        cx: &mut Context<'_>,
    ) -> Poll<Result<UiSnapshot, RuntimeError>> {
        let mut state = lock(&self.state);
        match state.instances.get(instance) {
            None => Poll::Ready(Err(RuntimeError::new(
                RuntimeErrorCode::InstanceNotFound,
                "app instance is not running",
            ))),
            Some(entry) if entry.stopped => Poll::Ready(Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                "app instance has stopped",
            ))),
            Some(entry) if entry.snapshot.revision() != seen_revision => {
                Poll::Ready(Ok(entry.snapshot.clone()))
            }
            Some(_) => {
                state.waiters.push((instance.clone(), cx.waker().clone()));
                Poll::Pending
            }
        }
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

struct PendingRunCompletion;

impl Future for PendingRunCompletion {
    type Output = Result<(), RuntimeError>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Pending
    }
}

impl BridgeDriver for TestDriver {
    fn start_app(
        &self,
        app: LuaPackage,
        _plugins: Vec<LuaPackage>,
    ) -> BridgeFuture<Result<AppInstanceId, RuntimeError>> {
        let gate = lock(&self.backend.state).start_gate.clone();
        lock(&self.backend.state)
            .start_requests
            .push(app.id().as_str().to_owned());
        let backend = Arc::clone(&self.backend);
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.wait().await;
            }
            backend.complete_start()
        })
    }

    fn stop_app(&self, instance: AppInstanceId) -> BridgeFuture<Result<(), RuntimeError>> {
        let gate = lock(&self.backend.state).stop_gate.clone();
        lock(&self.backend.state)
            .stop_requests
            .push(instance.clone());
        let backend = Arc::clone(&self.backend);
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.wait().await;
            }
            backend.complete_stop(&instance)
        })
    }

    fn ui_snapshot(&self, instance: &AppInstanceId) -> Result<UiSnapshot, RuntimeError> {
        self.backend.ui_snapshot(instance)
    }

    fn wait_ui_snapshot(
        &self,
        instance: AppInstanceId,
        seen_revision: u64,
    ) -> BridgeFuture<Result<UiSnapshot, RuntimeError>> {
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
        let (error, gate) = {
            let mut state = lock(&self.backend.state);
            state.action_requests.push(request);
            (state.action_error.clone(), state.action_gate.clone())
        };
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.wait().await;
            }
            match error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        })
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
        let run_id = self.backend.create_run(instance.clone(), command, input)?;
        Ok(BridgeStartedRun::new(
            run_id,
            Box::pin(PendingRunCompletion),
        ))
    }

    fn steer_run(&self, request: RunSteerRequest) -> Result<RunSteerReceipt, RuntimeError> {
        self.backend.steer_run(request)
    }

    fn cancel_run(&self, run: &RunId) -> bool {
        self.backend.cancel_run(run)
    }

    fn wait_run_event(
        &self,
        run: RunId,
        _since: RunEventSequence,
    ) -> BridgeFuture<Result<RunEventStreamOutcome, RuntimeError>> {
        Box::pin(FakeRunEventWaitFuture {
            backend: Arc::clone(&self.backend),
            run,
        })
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

fn text_view(
    contribution: &str,
    slot: UiSlot,
    title: Option<&str>,
    content: &str,
) -> UiViewSnapshot {
    UiViewSnapshot::new(
        UiContributionId::from(contribution),
        slot,
        title.map(str::to_owned),
        UiTree::new(UiNode::Column {
            key: UiKey::new("root"),
            label: Some(format!("{contribution} view")),
            style: UiStyle::default(),
            children: vec![UiNode::Text {
                key: UiKey::new("text"),
                text: content.to_owned(),
                style: UiStyle::default(),
            }],
        }),
    )
}

fn image_view(
    contribution: &str,
    slot: UiSlot,
    title: Option<&str>,
    tree: UiTree,
) -> UiViewSnapshot {
    UiViewSnapshot::new(
        UiContributionId::from(contribution),
        slot,
        title.map(str::to_owned),
        tree,
    )
}

fn button_view(
    contribution: &str,
    slot: UiSlot,
    title: Option<&str>,
    content: &str,
    button_label: &str,
    token: u64,
) -> UiViewSnapshot {
    UiViewSnapshot::new(
        UiContributionId::from(contribution),
        slot,
        title.map(str::to_owned),
        UiTree::new(UiNode::Column {
            key: UiKey::new("root"),
            label: Some(format!("{contribution} view")),
            style: UiStyle::default(),
            children: vec![
                UiNode::Text {
                    key: UiKey::new("text"),
                    text: content.to_owned(),
                    style: UiStyle::default(),
                },
                UiNode::Button {
                    key: UiKey::new("send"),
                    label: button_label.to_owned(),
                    action: UiActionToken::for_test(token),
                    draft_input: None,
                    style: UiStyle::default(),
                },
            ],
        }),
    )
}

fn snapshot_for(instance: &AppInstanceId, revision: u64, views: Vec<UiViewSnapshot>) -> UiSnapshot {
    UiSnapshot::new(instance.clone(), revision, views)
}

fn start_snapshot(instance: &AppInstanceId) -> UiSnapshot {
    snapshot_for(
        instance,
        1,
        vec![button_view(
            "test.app",
            UiSlot::Main,
            Some("Test App"),
            "ready",
            "Send",
            11,
        )],
    )
}

fn test_package(name: &str) -> LuaPackage {
    LuaPackage::new(name, "1.0.0").with_source(PackageSource::inline(
        "freya.app.command('noop', function() return true end)",
        format!("@{name}/init.lua"),
    ))
}

fn launch_config(title: &str, appearance: UiAppearance, apps: Vec<ShellApp>) -> ShellConfig {
    let mut config = ShellConfig::new(title, (1024.0, 700.0))
        .with_min_size((640.0, 420.0))
        .with_appearance(appearance);
    for app in apps {
        config = config.with_app(app);
    }
    config
}

fn launch_key(package_id: &str) -> String {
    format!("freya-shell:launch:{package_id}")
}

struct Fixture {
    backend: Arc<TestBackend>,
    controller: Rc<ShellController>,
    rune: RuneRuntime<ShellState>,
}

impl Fixture {
    fn new(config: ShellConfig) -> Self {
        let backend = Arc::new(TestBackend::default());
        let driver: Arc<dyn BridgeDriver> = Arc::new(TestDriver {
            backend: Arc::clone(&backend),
        });
        let shell = match RuneShell::with_driver(driver, config, BridgeConfig::default()) {
            Ok(shell) => shell,
            Err(error) => panic!("failed to build the rune shell: {error}"),
        };
        let controller = shell.controller();
        let rune = shell.headless_runtime(Env::new(false, 1.0));
        Self {
            backend,
            controller,
            rune,
        }
    }

    fn render(&mut self) -> Rendered {
        let _changed = self.rune.frame(0.0);
        Rendered::new(&self.rune)
    }

    fn start(&mut self) -> AppInstanceId {
        if let Err(error) = self.rune.state.launch_app(0) {
            panic!("launching the fixture app failed: {error}");
        }
        let expected = AppInstanceId::for_test(1);
        assert!(
            wait_for_state(&mut self.rune, Duration::from_secs(10), |state| {
                state.active_instance() == Some(&expected)
                    && state
                        .presentation()
                        .snapshot()
                        .is_some_and(|snapshot| snapshot.revision() == 1)
            }),
            "the fixture app did not start and publish its first snapshot"
        );
        expected
    }

    fn publish(&mut self, snapshot: UiSnapshot) {
        let expected_revision = snapshot.revision();
        self.backend.publish_snapshot(snapshot);
        assert!(
            wait_for_state(&mut self.rune, Duration::from_secs(10), |state| {
                state
                    .presentation()
                    .snapshot()
                    .is_some_and(|current| current.revision() == expected_revision)
            }),
            "the published snapshot revision {expected_revision} did not reach the shell"
        );
    }

    fn shutdown(self) {
        self.controller.shutdown();
    }
}

fn wait_for_state(
    rune: &mut RuneRuntime<ShellState>,
    timeout: Duration,
    mut ready: impl FnMut(&ShellState) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let _changed = rune.frame(1.0 / 60.0);
        if ready(&rune.state) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
}

fn wait_until(timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
}

fn click(runtime: &mut RuneRuntime<ShellState>, key: &str) {
    if let Err(error) = runtime.try_click(key) {
        panic!("clicking {key} failed: {error:?}");
    }
}

struct Rendered {
    elements: Vec<ElementInfo>,
    index_by_key: BTreeMap<String, usize>,
}

impl Rendered {
    fn new(runtime: &RuneRuntime<ShellState>) -> Self {
        let elements = runtime.elements();
        let mut index_by_key = BTreeMap::new();
        for (index, element) in elements.iter().enumerate() {
            if let Some(key) = &element.key {
                let _previous = index_by_key.insert(key.clone(), index);
            }
        }
        Self {
            elements,
            index_by_key,
        }
    }

    fn maybe(&self, key: &str) -> Option<&ElementInfo> {
        self.index_by_key
            .get(key)
            .map(|index| &self.elements[*index])
    }

    fn keyed(&self, key: &str) -> &ElementInfo {
        match self.maybe(key) {
            Some(element) => element,
            None => panic!("missing keyed element {key}"),
        }
    }

    fn index_of(&self, key: &str) -> usize {
        match self.index_by_key.get(key) {
            Some(index) => *index,
            None => panic!("missing keyed element {key}"),
        }
    }

    fn children(&self, parent: usize) -> impl Iterator<Item = &ElementInfo> {
        self.elements
            .iter()
            .filter(move |element| element.parent == Some(parent))
    }

    fn child_keys(&self, parent: usize) -> Vec<&str> {
        self.children(parent)
            .filter_map(|element| element.key.as_deref())
            .collect()
    }

    fn explicit_keys(&self) -> Vec<&str> {
        self.elements
            .iter()
            .filter_map(|element| element.key.as_deref())
            .collect()
    }
}

fn a11y_node_with_role_and_label<'a>(
    nodes: &'a [(rune::a11y::NodeId, A11yNode)],
    role: A11yRole,
    label: &str,
) -> &'a A11yNode {
    for (_, node) in nodes {
        if node.role() == role && node.label() == Some(label) {
            return node;
        }
    }
    panic!("no accessibility node with role {role:?} and label {label:?}");
}

#[test]
fn shell_composes_host_chrome_slots_ordered_views_titles_keys_and_roles() {
    let app = ShellApp::new("Alpha", test_package("example.alpha"));
    let config = launch_config("Freya Test Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    assert_eq!(
        fixture.rune.window_title(),
        Some("Freya Test Shell"),
        "the host window title comes from ShellConfig"
    );
    assert_eq!(
        fixture.rune.viewport(),
        (1024.0, 700.0),
        "the host window size comes from ShellConfig"
    );
    fixture.render();
    let instance = fixture.start();

    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![
            text_view("zeta.main", UiSlot::Main, None, "Zeta content"),
            button_view(
                "alpha.main",
                UiSlot::Main,
                Some("Alpha Chat"),
                "Alpha content",
                "Send alpha",
                201,
            ),
            text_view(
                "beta.sidebar",
                UiSlot::Sidebar,
                Some("Beta Sidebar"),
                "Sidebar content",
            ),
            text_view(
                "gamma.panel",
                UiSlot::Panel,
                Some("Gamma Panel"),
                "Panel content",
            ),
            text_view(
                "delta.status",
                UiSlot::Status,
                Some("Delta Status"),
                "Status content",
            ),
        ],
    ));
    let rendered = fixture.render();
    let light = tok::theme(false);

    let root = rendered.keyed("freya-shell:root");
    assert_eq!(root.role, "application");
    assert_eq!(root.label.as_deref(), Some("Freya Test Shell"));
    assert_eq!(root.accessible_name.as_deref(), Some("Freya Test Shell"));
    assert_eq!(root.fill, light.bg);

    let chrome = rendered.keyed("freya-shell:chrome");
    assert_eq!(chrome.role, "banner");
    assert_eq!(chrome.label.as_deref(), Some("Shell chrome"));
    assert_eq!(chrome.fill, light.card);
    assert_eq!(
        rendered.keyed("freya-shell:title").text.as_deref(),
        Some("Freya Test Shell")
    );
    assert_eq!(
        rendered.keyed("freya-shell:title").text_color,
        Some(light.text)
    );
    let launcher = rendered.keyed("freya-shell:launcher");
    assert_eq!(launcher.role, "navigation");
    assert_eq!(launcher.label.as_deref(), Some("Application launcher"));
    let launch = rendered.keyed(&launch_key("example.alpha"));
    assert_eq!(launch.role, "button");
    assert_eq!(launch.label.as_deref(), Some("Launch Alpha"));
    assert_eq!(launch.accessible_name.as_deref(), Some("Launch Alpha"));
    assert!(launch.focusable);
    assert_eq!(launch.fill, tok::accent(0, false));
    assert_eq!(
        rendered.keyed("freya-shell:appearance").label.as_deref(),
        Some("Switch to dark theme")
    );
    assert_eq!(
        rendered.keyed("freya-shell:stop").label.as_deref(),
        Some("Stop application")
    );

    let sidebar = rendered.keyed("freya-shell:slot:sidebar");
    assert_eq!(sidebar.role, "complementary");
    assert_eq!(sidebar.label.as_deref(), Some("Sidebar"));
    let main = rendered.keyed("freya-shell:slot:main");
    assert_eq!(main.role, "main");
    assert_eq!(main.label.as_deref(), Some("Main"));
    let panel = rendered.keyed("freya-shell:slot:panel");
    assert_eq!(panel.role, "region");
    assert_eq!(panel.label.as_deref(), Some("Panel"));
    let status = rendered.keyed("freya-shell:slot:status");
    assert_eq!(status.role, "region");
    assert_eq!(status.label.as_deref(), Some("Status"));
    let footer = rendered.keyed("freya-shell:footer");
    assert_eq!(footer.role, "contentinfo");
    assert_eq!(footer.label.as_deref(), Some("Shell status"));

    let main_index = rendered.index_of("freya-shell:slot:main");
    assert_eq!(
        rendered.child_keys(main_index),
        vec![
            "freya-shell:placeholder:main:test.app",
            "freya-shell:view:main:zeta.main",
            "freya-shell:view:main:alpha.main",
        ],
        "slot composition must preserve snapshot display order and keep a host placeholder for the retired start view"
    );
    let zeta = rendered.keyed("freya-shell:view:main:zeta.main");
    assert_eq!(zeta.role, "group");
    assert!(
        zeta.label.is_none(),
        "a view without a title leaves the host wrapper unlabeled"
    );
    assert!(
        rendered
            .maybe("freya-shell:view-title:main:zeta.main")
            .is_none(),
        "a view without a title must not render a title label"
    );
    let alpha = rendered.keyed("freya-shell:view:main:alpha.main");
    assert_eq!(alpha.role, "group");
    assert_eq!(alpha.label.as_deref(), Some("Alpha Chat"));
    let alpha_wrapper = rendered.index_of("freya-shell:view:main:alpha.main");
    let alpha_title = rendered.keyed("freya-shell:view-title:main:alpha.main");
    assert_eq!(alpha_title.text.as_deref(), Some("Alpha Chat"));
    assert_eq!(alpha_title.text_color, Some(light.text));
    assert!(
        rendered.children(alpha_wrapper).any(|element| {
            element.key.as_deref() == Some("freya-shell:view-title:main:alpha.main")
        }),
        "a titled view renders its host title inside its wrapper"
    );

    let zeta_root = rendered.index_of("freya:zeta.main:root");
    let alpha_root = rendered.index_of("freya:alpha.main:root");
    assert_eq!(
        rendered.elements[zeta_root].parent,
        Some(rendered.index_of("freya-shell:view:main:zeta.main"))
    );
    assert_eq!(rendered.elements[alpha_root].parent, Some(alpha_wrapper));
    assert_eq!(
        rendered.keyed("freya:alpha.main:text").text.as_deref(),
        Some("Alpha content")
    );
    let alpha_text = rendered.keyed("freya:alpha.main:text");
    assert_eq!(alpha_text.text_color, Some(light.text));
    assert_eq!(rendered.keyed("freya:alpha.main:send").role, "button");
    assert_eq!(
        rendered.keyed("freya:alpha.main:send").label.as_deref(),
        Some("Send alpha")
    );

    let sidebar_index = rendered.index_of("freya-shell:slot:sidebar");
    assert_eq!(
        rendered.child_keys(sidebar_index),
        vec!["freya-shell:view:sidebar:beta.sidebar"]
    );
    assert_eq!(
        rendered.keyed("freya:beta.sidebar:text").text.as_deref(),
        Some("Sidebar content")
    );
    let panel_index = rendered.index_of("freya-shell:slot:panel");
    assert_eq!(
        rendered.child_keys(panel_index),
        vec!["freya-shell:view:panel:gamma.panel"]
    );
    let status_index = rendered.index_of("freya-shell:slot:status");
    assert_eq!(
        rendered.child_keys(status_index),
        vec!["freya-shell:view:status:delta.status"]
    );

    let mut keys = rendered.explicit_keys();
    keys.sort_unstable();
    let unique: std::collections::BTreeSet<&str> = keys.iter().copied().collect();
    assert_eq!(
        unique.len(),
        keys.len(),
        "host and package keys must not collide"
    );

    let a11y = fixture.rune.accessibility_tree();
    let application =
        a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Application, "Freya Test Shell");
    assert_eq!(application.label(), Some("Freya Test Shell"));
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Banner, "Shell chrome");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Navigation, "Application launcher");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Complementary, "Sidebar");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Main, "Main");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Region, "Panel");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Region, "Status");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::ContentInfo, "Shell status");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Group, "Alpha Chat");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Button, "Launch Alpha");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Button, "Send alpha");

    let chrome_index = rendered.index_of("freya-shell:chrome");
    let alpha_wrapper_index = rendered.index_of("freya-shell:view:main:alpha.main");
    let alpha_parent = rendered.elements[alpha_wrapper_index].parent;
    assert_ne!(
        alpha_parent,
        Some(chrome_index),
        "package views render only inside authorized slots, never in host chrome"
    );

    fixture.shutdown();
}

#[test]
fn empty_and_missing_snapshots_render_host_placeholders_in_every_slot() {
    let app = ShellApp::new("Alpha", test_package("example.alpha"));
    let config = launch_config("Empty Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let rendered = fixture.render();

    assert_eq!(fixture.rune.state.status(), &BridgeStatus::Idle);
    assert!(fixture.rune.state.active_instance().is_none());
    assert!(fixture.rune.state.presentation().snapshot().is_none());
    for slot in ["main", "sidebar", "panel", "status"] {
        assert!(
            rendered
                .maybe(&format!("freya-shell:slot:{slot}"))
                .is_some(),
            "every semantic slot region is present without a snapshot"
        );
    }
    assert_eq!(
        rendered.keyed("freya-shell:empty:main").text.as_deref(),
        Some("No application running")
    );
    assert_eq!(
        rendered.keyed("freya-shell:empty:sidebar").text.as_deref(),
        Some("No sidebar content")
    );
    assert_eq!(
        rendered.keyed("freya-shell:empty:panel").text.as_deref(),
        Some("No panel content")
    );
    assert_eq!(
        rendered.keyed("freya-shell:empty:status").text.as_deref(),
        Some("No status content")
    );
    assert!(
        !rendered
            .explicit_keys()
            .iter()
            .any(|key| key.starts_with("freya:")),
        "no package-scoped key may appear before an application snapshot exists"
    );
    let _ = fixture.rune.frame(0.0);
    let _ = fixture.rune.frame(1.0 / 60.0);

    let instance = fixture.start();
    fixture.publish(snapshot_for(&instance, 2, Vec::new()));
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:empty:main").text.as_deref(),
        Some("No main views")
    );
    assert_eq!(
        rendered.keyed("freya-shell:empty:sidebar").text.as_deref(),
        Some("No sidebar views")
    );
    assert_eq!(
        rendered.keyed("freya-shell:empty:panel").text.as_deref(),
        Some("No panel views")
    );
    assert_eq!(
        rendered.keyed("freya-shell:empty:status").text.as_deref(),
        Some("No status views")
    );
    assert!(
        !rendered
            .explicit_keys()
            .iter()
            .any(|key| key.starts_with("freya:")),
        "an empty snapshot renders no package-scoped elements"
    );
    fixture.shutdown();
}

#[test]
fn shell_theme_toggles_between_light_and_dark_closed_rune_tokens() {
    let app = ShellApp::new("Alpha", test_package("example.alpha"));
    let config = launch_config("Theme Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let _instance = fixture.start();
    let rendered = fixture.render();
    let light = tok::theme(false);
    let dark = tok::theme(true);

    assert_eq!(fixture.rune.state.appearance(), UiAppearance::Light);
    assert_eq!(rendered.keyed("freya-shell:root").fill, light.bg);
    assert_eq!(rendered.keyed("freya-shell:chrome").fill, light.card);
    assert_eq!(
        rendered.keyed(&launch_key("example.alpha")).fill,
        tok::accent(0, false)
    );
    assert_eq!(rendered.keyed(MAIN_TEXT_KEY).text_color, Some(light.text));
    assert_eq!(
        rendered.keyed("freya-shell:appearance").label.as_deref(),
        Some("Switch to dark theme")
    );
    assert_ne!(light.bg, dark.bg);
    assert_ne!(light.text, dark.text);

    click(&mut fixture.rune, "freya-shell:appearance");
    let rendered = fixture.render();
    assert_eq!(fixture.rune.state.appearance(), UiAppearance::Dark);
    assert_eq!(rendered.keyed("freya-shell:root").fill, dark.bg);
    assert_eq!(rendered.keyed("freya-shell:chrome").fill, dark.card);
    assert_eq!(
        rendered.keyed(&launch_key("example.alpha")).fill,
        tok::accent(0, true)
    );
    assert_eq!(rendered.keyed(MAIN_TEXT_KEY).text_color, Some(dark.text));
    assert_eq!(
        rendered.keyed("freya-shell:appearance").label.as_deref(),
        Some("Switch to light theme")
    );

    click(&mut fixture.rune, "freya-shell:appearance");
    let rendered = fixture.render();
    assert_eq!(fixture.rune.state.appearance(), UiAppearance::Light);
    assert_eq!(rendered.keyed("freya-shell:root").fill, light.bg);

    fixture.rune.state.set_appearance(UiAppearance::Dark);
    assert_eq!(fixture.rune.state.appearance(), UiAppearance::Dark);
    fixture.shutdown();

    let dark_app = ShellApp::new("Alpha", test_package("example.alpha"));
    let mut dark_fixture = Fixture::new(launch_config(
        "Dark Shell",
        UiAppearance::Dark,
        vec![dark_app],
    ));
    let _instance = dark_fixture.start();
    let rendered = dark_fixture.render();
    assert_eq!(rendered.keyed("freya-shell:root").fill, dark.bg);
    assert_eq!(rendered.keyed("freya-shell:chrome").fill, dark.card);
    assert_eq!(rendered.keyed(MAIN_TEXT_KEY).text_color, Some(dark.text));
    dark_fixture.shutdown();
}

#[test]
fn launch_and_stop_entry_points_route_non_blocking_commands_through_the_bridge() {
    let app = ShellApp::new("Alpha", test_package("examples.alpha"));
    let config = launch_config("Navigation Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let _rendered = fixture.render();

    let start_gate = Gate::default();
    fixture.backend.set_start_gate(Some(start_gate.clone()));
    click(&mut fixture.rune, &launch_key("examples.alpha"));
    let _changed = fixture.rune.frame(0.0);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Starting
        }),
        "the UI thread must stay responsive and show Starting while the driver is blocked"
    );
    assert!(wait_until(Duration::from_secs(10), || {
        fixture.backend.start_requests() == vec!["examples.alpha".to_owned()]
    }));
    assert_eq!(fixture.rune.state.active_instance(), None);
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:status").text.as_deref(),
        Some("Starting application")
    );
    assert_eq!(
        rendered.keyed("freya-shell:empty:main").text.as_deref(),
        Some("No application running")
    );

    start_gate.open();
    let instance = AppInstanceId::for_test(1);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Running(instance.clone())
        }),
        "the running status did not reach the shell after the driver completed"
    );
    assert_eq!(fixture.rune.state.active_instance(), Some(&instance));
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:status").text.as_deref(),
        Some(format!("Running {}", instance.as_str()).as_str())
    );
    assert_eq!(rendered.keyed(MAIN_TEXT_KEY).text.as_deref(), Some("ready"));

    let stop_gate = Gate::default();
    fixture.backend.set_stop_gate(Some(stop_gate.clone()));
    click(&mut fixture.rune, "freya-shell:stop");
    let _changed = fixture.rune.frame(0.0);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Stopping(instance.clone())
        }),
        "the UI thread must show Stopping while the stop driver is blocked"
    );
    assert!(wait_until(Duration::from_secs(10), || {
        fixture.backend.stop_requests() == vec![instance.clone()]
    }));
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:status").text.as_deref(),
        Some(format!("Stopping {}", instance.as_str()).as_str())
    );

    stop_gate.open();
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Idle && state.presentation().snapshot().is_none()
        }),
        "the shell did not return to idle after the stop completed"
    );
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:status").text.as_deref(),
        Some("Idle")
    );
    assert_eq!(
        rendered.keyed("freya-shell:empty:main").text.as_deref(),
        Some("No application running")
    );

    assert_eq!(
        fixture.rune.state.launch_app(9),
        Err(ShellRequestError::UnknownApp(9))
    );
    assert_eq!(fixture.backend.start_requests().len(), 1);
    assert_eq!(fixture.backend.stop_requests().len(), 1);

    let direct = test_package("examples.direct");
    match fixture.controller.start_app(direct, Vec::new()) {
        Ok(()) => {}
        Err(error) => panic!("controller start failed: {error}"),
    }
    let second_instance = AppInstanceId::for_test(2);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Running(second_instance.clone())
        }),
        "the controller entry point did not start the second instance"
    );
    assert_eq!(
        fixture.backend.start_requests(),
        vec!["examples.alpha".to_owned(), "examples.direct".to_owned()]
    );
    match fixture.controller.stop_app() {
        Ok(()) => {}
        Err(error) => panic!("controller stop failed: {error}"),
    }
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Idle
        }),
        "the controller stop entry point did not return the shell to idle"
    );
    fixture.shutdown();
}

#[test]
fn start_failures_surface_cached_bridge_diagnostics_in_host_status() {
    let app = ShellApp::new("Broken", test_package("examples.broken"));
    let config = launch_config("Diagnostics Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let _rendered = fixture.render();
    fixture.backend.set_start_error(Some(RuntimeError::new(
        RuntimeErrorCode::InvalidArgument,
        "bad package",
    )));

    click(&mut fixture.rune, &launch_key("examples.broken"));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Idle
                && state.diagnostics().last().is_some_and(|diagnostic| {
                    diagnostic.kind() == BridgeDiagnosticKind::StartFailed
                })
        }),
        "the start failure diagnostic did not reach the shell"
    );
    let rendered = fixture.render();
    let diagnostic = rendered.keyed("freya-shell:diagnostic");
    assert_eq!(
        diagnostic.text.as_deref(),
        Some("Start failed: bad package")
    );
    assert_eq!(diagnostic.text_color, Some(tok::accent(2, false)));
    assert_eq!(
        rendered.keyed("freya-shell:status").text.as_deref(),
        Some("Idle")
    );
    assert_eq!(
        rendered.keyed("freya-shell:empty:main").text.as_deref(),
        Some("No application running")
    );
    fixture.shutdown();
}

#[test]
fn bridge_snapshot_wake_updates_the_shell_and_action_sink_enqueues_requests() {
    let app = ShellApp::new("Alpha", test_package("examples.alpha"));
    let config = launch_config("Wake Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    let rendered = fixture.render();
    assert_eq!(rendered.keyed(MAIN_TEXT_KEY).text.as_deref(), Some("ready"));
    assert_eq!(rendered.keyed(MAIN_BUTTON_KEY).role, "button");
    assert!(fixture.backend.actions().is_empty());

    click(&mut fixture.rune, MAIN_BUTTON_KEY);
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.actions() == vec![UiActionToken::for_test(11)]
        }),
        "the mapped package button did not enqueue its action through the bridge"
    );

    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![button_view(
            "test.app",
            UiSlot::Main,
            Some("Test App"),
            "updated",
            "Send",
            12,
        )],
    ));
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed(MAIN_TEXT_KEY).text.as_deref(),
        Some("updated")
    );
    assert_eq!(
        rendered.keyed("freya-shell:title").text.as_deref(),
        Some("Wake Shell")
    );
    assert_eq!(
        rendered.keyed("freya-shell:status").text.as_deref(),
        Some(format!("Running {}", instance.as_str()).as_str())
    );

    click(&mut fixture.rune, MAIN_BUTTON_KEY);
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.actions()
                == vec![UiActionToken::for_test(11), UiActionToken::for_test(12)]
        }),
        "the updated snapshot action token did not reach the runtime bridge"
    );
    fixture.shutdown();
}

#[test]
fn invalid_snapshots_render_host_placeholders_without_panicking() {
    let app = ShellApp::new("Alpha", test_package("examples.alpha"));
    let config = launch_config("Guard Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    let _rendered = fixture.render();

    let other_instance = AppInstanceId::for_test(99);
    fixture.rune.state.presentation = BridgePresentation::for_test(
        BridgeStatus::Running(instance.clone()),
        Some(snapshot_for(
            &other_instance,
            9,
            vec![text_view(
                "bad.main",
                UiSlot::Main,
                Some("Bad"),
                "Bad content",
            )],
        )),
    );
    fixture.rune.invalidate();
    let rendered = fixture.render();
    let main_placeholder = rendered.keyed("freya-shell:empty:main");
    assert_eq!(
        main_placeholder.text.as_deref(),
        Some("The application snapshot does not match the active instance")
    );
    assert_eq!(main_placeholder.text_color, Some(tok::accent(2, false)));
    assert!(
        rendered.maybe("freya:bad.main:root").is_none(),
        "a snapshot for another instance must not be mapped"
    );
    assert!(rendered.maybe("freya-shell:chrome").is_some());

    fixture.rune.state.presentation = BridgePresentation::for_test(
        BridgeStatus::Idle,
        Some(snapshot_for(
            &instance,
            10,
            vec![text_view("idle.main", UiSlot::Main, Some("Idle"), "Idle")],
        )),
    );
    fixture.rune.invalidate();
    let rendered = fixture.render();
    let main_placeholder = rendered.keyed("freya-shell:empty:main");
    assert_eq!(
        main_placeholder.text.as_deref(),
        Some("The application snapshot has no active instance")
    );
    assert!(rendered.maybe("freya:idle.main:root").is_none());

    fixture.rune.state.presentation = BridgePresentation::for_test(
        BridgeStatus::Running(instance.clone()),
        Some(snapshot_for(
            &instance,
            11,
            vec![
                text_view("dup.main", UiSlot::Main, Some("First"), "First"),
                text_view("dup.main", UiSlot::Main, Some("Second"), "Second"),
            ],
        )),
    );
    fixture.rune.invalidate();
    let rendered = fixture.render();
    let main_placeholder = rendered.keyed("freya-shell:empty:main");
    assert_eq!(
        main_placeholder.text.as_deref(),
        Some("The application snapshot repeats contribution dup.main")
    );
    assert!(
        rendered.maybe("freya:dup.main:root").is_none(),
        "a snapshot with duplicate contribution ids must not be mapped"
    );
    fixture.shutdown();
}

#[test]
fn shell_state_request_errors_report_unavailable_and_closed_bridges() {
    let config = ShellConfig::default();
    let backend = Arc::new(TestBackend::default());
    let driver: Arc<dyn BridgeDriver> = Arc::new(TestDriver { backend });
    let shell = match RuneShell::with_driver(driver, config, BridgeConfig::default()) {
        Ok(shell) => shell,
        Err(error) => panic!("failed to build shell: {error}"),
    };
    let controller = shell.controller();
    let mut rune = shell.headless_runtime(Env::new(false, 1.0));
    let _ = rune.frame(0.0);
    assert_eq!(rune.state.stop_app(), Ok(()));
    controller.shutdown();
    assert_eq!(
        rune.state.stop_app(),
        Err(ShellRequestError::Submit(BridgeSubmitError::Closed))
    );
    assert_eq!(
        rune.state.launch_app(0),
        Err(ShellRequestError::UnknownApp(0))
    );
    assert_eq!(controller.stop_app(), Err(BridgeSubmitError::Closed));

    let detached = ShellState::new(
        ShellConfig::default()
            .with_app(ShellApp::new("Detached", test_package("examples.detached"))),
        Rc::new(std::cell::OnceCell::new()),
    );
    assert_eq!(detached.launch_app(0), Err(ShellRequestError::Unavailable));
    assert_eq!(detached.stop_app(), Err(ShellRequestError::Unavailable));
}

fn prompt_view(
    contribution: &str,
    slot: UiSlot,
    status_text: &str,
    prompt_value: &str,
    prompt_token: u64,
) -> UiViewSnapshot {
    UiViewSnapshot::new(
        UiContributionId::from(contribution),
        slot,
        Some("Prompt".to_owned()),
        UiTree::new(UiNode::Column {
            key: UiKey::new("root"),
            label: None,
            style: UiStyle::default(),
            children: vec![
                UiNode::Text {
                    key: UiKey::new("status"),
                    text: status_text.to_owned(),
                    style: UiStyle::default(),
                },
                UiNode::TextInput {
                    key: UiKey::new("prompt"),
                    label: "Prompt".to_owned(),
                    value: Some(prompt_value.to_owned()),
                    placeholder: Some("Write a message".to_owned()),
                    action: UiActionToken::for_test(prompt_token),
                    style: UiStyle::default(),
                },
            ],
        }),
    )
}

fn controls_view(
    contribution: &str,
    button_token: u64,
    select_token: u64,
    checkbox_token: u64,
    selected: &str,
    checked: bool,
) -> UiViewSnapshot {
    UiViewSnapshot::new(
        UiContributionId::from(contribution),
        UiSlot::Main,
        None,
        UiTree::new(UiNode::Column {
            key: UiKey::new("root"),
            label: None,
            style: UiStyle::default(),
            children: vec![
                UiNode::Button {
                    key: UiKey::new("send"),
                    label: "Send".to_owned(),
                    action: UiActionToken::for_test(button_token),
                    draft_input: None,
                    style: UiStyle::default(),
                },
                UiNode::Select {
                    key: UiKey::new("model"),
                    label: "Model".to_owned(),
                    options: vec![UiOption::new("a", "A"), UiOption::new("b", "B")],
                    selected: Some(selected.to_owned()),
                    action: UiActionToken::for_test(select_token),
                    style: UiStyle::default(),
                },
                UiNode::Checkbox {
                    key: UiKey::new("flag"),
                    label: "Flag".to_owned(),
                    checked,
                    action: UiActionToken::for_test(checkbox_token),
                    style: UiStyle::default(),
                },
            ],
        }),
    )
}

fn scoped(contribution: &str, node_key: &str) -> String {
    crate::presentation::scoped_node_key(&UiContributionId::from(contribution), node_key)
}

fn wait_for_action_count(fixture: &Fixture, expected: usize) -> Vec<UiActionRequest> {
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.action_requests().len() == expected
        }),
        "expected {expected} dispatched UI actions, got {}",
        fixture.backend.action_requests().len()
    );
    fixture.backend.action_requests()
}

fn request_value(request: &UiActionRequest, field: &str) -> Option<HostValue> {
    request.values().get(field).cloned()
}

#[test]
fn shell_controlled_text_input_roundtrips_focus_caret_ime_and_new_tokens() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Controlled Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![prompt_view("test.app", UiSlot::Main, "rev 2", "Ada", 501)],
    ));
    let rendered = fixture.render();
    let prompt_key = scoped("test.app", "prompt");
    let prompt = rendered.keyed(&prompt_key);
    assert_eq!(prompt.role, "textbox");
    assert_eq!(prompt.label.as_deref(), Some("Prompt"));
    assert!(prompt.focusable);

    click(&mut fixture.rune, &prompt_key);
    let _changed = fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.presented_focus_key(),
        Some(prompt_key.as_str())
    );
    fixture.rune.key(KeyEvent {
        key: Key::Text("!".to_owned()),
        mods: Mods::default(),
    });
    let _changed = fixture.rune.frame(0.0);
    match fixture
        .rune
        .state
        .presentation_state()
        .text_input(&prompt_key)
    {
        Some(input) => {
            assert_eq!(input.text(), "Ada!");
            assert_eq!(input.selection(), (4, 4));
            assert!(input.is_focused());
        }
        None => panic!("the shell must hold controlled state for {prompt_key}"),
    }
    assert!(
        fixture.backend.actions().is_empty(),
        "local typing must not dispatch actions"
    );

    fixture.rune.key(KeyEvent::from(Key::Enter));
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 1);
    assert_eq!(requests[0].token(), UiActionToken::for_test(501));
    assert_eq!(
        request_value(&requests[0], "value"),
        Some(HostValue::String("Ada!".to_owned()))
    );

    // A newer snapshot revision replaces the rendered tree and token while
    // preserving local focus, caret and draft; the old token is no longer
    // pending, so the new tree token submits next.
    fixture.publish(snapshot_for(
        &instance,
        3,
        vec![prompt_view("test.app", UiSlot::Main, "rev 3", "Ada!", 502)],
    ));
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya:test.app:status").text.as_deref(),
        Some("rev 3")
    );
    assert_eq!(
        fixture.rune.presented_focus_key(),
        Some(prompt_key.as_str())
    );
    match fixture
        .rune
        .state
        .presentation_state()
        .text_input(&prompt_key)
    {
        Some(input) => {
            assert_eq!(input.text(), "Ada!");
            assert_eq!(input.selection(), (4, 4));
            assert!(input.is_focused());
        }
        None => panic!("the controlled input state disappeared after refresh"),
    }
    assert_eq!(
        fixture
            .rune
            .state
            .presentation_state()
            .pending_action(&prompt_key),
        None
    );
    fixture.rune.key(KeyEvent::from(Key::Enter));
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 2);
    assert_eq!(requests[1].token(), UiActionToken::for_test(502));
    assert_eq!(
        request_value(&requests[1], "value"),
        Some(HostValue::String("Ada!".to_owned()))
    );

    // A clean external value change updates the draft while preserving focus.
    fixture.publish(snapshot_for(
        &instance,
        4,
        vec![prompt_view("test.app", UiSlot::Main, "rev 4", "Grace", 503)],
    ));
    let _rendered = fixture.render();
    assert_eq!(
        fixture.rune.presented_focus_key(),
        Some(prompt_key.as_str())
    );
    match fixture
        .rune
        .state
        .presentation_state()
        .text_input(&prompt_key)
    {
        Some(input) => {
            assert_eq!(input.text(), "Grace");
            assert_eq!(input.selection(), (4, 4));
            assert!(input.is_focused());
        }
        None => panic!("the controlled input state disappeared after external update"),
    }

    // A snapshot update delivered while the input method is composing must not
    // interrupt the preedit or overwrite the draft.
    fixture
        .rune
        .ime(Ime::Preedit("に".to_owned(), Some((0, 3)), Vec::new()));
    let _changed = fixture.rune.frame(0.0);
    assert_eq!(fixture.rune.focused_preedit(), Some(("に", Some((0, 3)))));
    fixture.publish(snapshot_for(
        &instance,
        5,
        vec![prompt_view(
            "test.app",
            UiSlot::Main,
            "rev 5",
            "Server",
            504,
        )],
    ));
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya:test.app:status").text.as_deref(),
        Some("rev 5")
    );
    assert_eq!(
        fixture.rune.focused_preedit(),
        Some(("に", Some((0, 3)))),
        "snapshot refresh must not interrupt IME composition"
    );
    assert_eq!(
        fixture.rune.presented_focus_key(),
        Some(prompt_key.as_str())
    );
    match fixture
        .rune
        .state
        .presentation_state()
        .text_input(&prompt_key)
    {
        Some(input) => {
            assert_eq!(input.text(), "Grace");
            assert_eq!(input.preedit().map(|(text, _)| text), Some("に"));
            assert!(input.is_composing());
        }
        None => panic!("the controlled input state disappeared during composition"),
    }

    fixture.rune.ime(Ime::Commit("日".to_owned()));
    let _changed = fixture.rune.frame(0.0);
    match fixture
        .rune
        .state
        .presentation_state()
        .text_input(&prompt_key)
    {
        Some(input) => {
            assert_eq!(input.text(), "Grac日e");
            assert!(!input.is_composing());
        }
        None => panic!("the controlled input state disappeared after composition commit"),
    }
    fixture.rune.key(KeyEvent::from(Key::Enter));
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 3);
    assert_eq!(requests[2].token(), UiActionToken::for_test(504));
    assert_eq!(
        request_value(&requests[2], "value"),
        Some(HostValue::String("Grac日e".to_owned()))
    );

    // Stopping the app clears the controlled editor state with the snapshot.
    click(&mut fixture.rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Idle && state.presentation().snapshot().is_none()
        }),
        "stopping the app did not clear the shell presentation"
    );
    assert!(fixture
        .rune
        .state
        .presentation_state()
        .text_input(&prompt_key)
        .is_none());
    assert!(fixture
        .rune
        .state
        .presentation_state()
        .instance_id()
        .is_none());
    fixture.shutdown();
}

#[test]
fn shell_controls_reconcile_snapshots_guard_double_dispatch_and_release_on_diagnostic() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Controls Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![controls_view("test.app", 601, 602, 603, "a", true)],
    ));
    let _rendered = fixture.render();
    let send_key = scoped("test.app", "send");
    let model_key = scoped("test.app", "model");
    let flag_key = scoped("test.app", "flag");

    let action_gate = Gate::default();
    fixture.backend.set_action_gate(Some(action_gate.clone()));
    click(&mut fixture.rune, &flag_key);
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 1);
    assert_eq!(requests[0].token(), UiActionToken::for_test(603));
    assert_eq!(
        request_value(&requests[0], "checked"),
        Some(HostValue::Bool(false))
    );
    let a11y = fixture.rune.accessibility_tree();
    let flag = a11y_node_with_role_and_label(&a11y.nodes, A11yRole::CheckBox, "Flag");
    assert_eq!(flag.toggled(), Some(Toggled::False));
    assert_eq!(
        fixture
            .rune
            .state
            .presentation_state()
            .pending_action(&flag_key),
        Some(UiActionToken::for_test(603))
    );
    click(&mut fixture.rune, &flag_key);
    let _changed = fixture.rune.frame(0.0);
    assert_eq!(
        fixture.backend.action_requests().len(),
        1,
        "a pending checkbox action must not double-dispatch"
    );
    action_gate.open();
    fixture.backend.set_action_gate(None);

    fixture.publish(snapshot_for(
        &instance,
        3,
        vec![controls_view("test.app", 611, 612, 613, "b", false)],
    ));
    let _rendered = fixture.render();
    assert_eq!(
        fixture
            .rune
            .state
            .presentation_state()
            .pending_action(&flag_key),
        None
    );
    let a11y = fixture.rune.accessibility_tree();
    let flag = a11y_node_with_role_and_label(&a11y.nodes, A11yRole::CheckBox, "Flag");
    assert_eq!(flag.toggled(), Some(Toggled::False));

    click(&mut fixture.rune, &send_key);
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 2);
    assert_eq!(requests[1].token(), UiActionToken::for_test(611));
    assert_eq!(
        requests[1].values(),
        &HostValue::map(std::iter::empty::<(String, HostValue)>())
    );
    click(&mut fixture.rune, &model_key);
    let _changed = fixture.rune.frame(0.0);
    click(&mut fixture.rune, &format!("{model_key}:option:b"));
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 3);
    assert_eq!(requests[2].token(), UiActionToken::for_test(612));
    assert_eq!(
        request_value(&requests[2], "selected"),
        Some(HostValue::String("b".to_owned()))
    );
    click(&mut fixture.rune, &flag_key);
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 4);
    assert_eq!(requests[3].token(), UiActionToken::for_test(613));
    assert_eq!(
        request_value(&requests[3], "checked"),
        Some(HostValue::Bool(true))
    );

    // A newer revision clears the pending guards recorded by the clicks above.
    fixture.publish(snapshot_for(
        &instance,
        4,
        vec![controls_view("test.app", 621, 622, 623, "b", false)],
    ));
    let _rendered = fixture.render();
    // A bridge diagnostic releases the pending guard so the user may retry
    // without waiting for a new snapshot revision.
    fixture.backend.set_action_error(Some(RuntimeError::new(
        RuntimeErrorCode::UiActionFailed,
        "action exploded",
    )));
    click(&mut fixture.rune, &send_key);
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 5);
    assert_eq!(requests[4].token(), UiActionToken::for_test(621));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state
                .diagnostics()
                .last()
                .is_some_and(|diagnostic| diagnostic.kind() == BridgeDiagnosticKind::ActionFailed)
        }),
        "the action failure diagnostic did not reach the shell"
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation_state()
            .pending_action(&send_key),
        None,
        "a bridge diagnostic must release pending interaction guards"
    );
    fixture.backend.set_action_error(None);
    click(&mut fixture.rune, &send_key);
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 6);
    assert_eq!(
        requests[5].token(),
        UiActionToken::for_test(621),
        "retry after a failed action uses the current revision token"
    );
    fixture.shutdown();
}

#[test]
fn shell_scroll_offset_is_retained_across_snapshot_refresh() {
    fn scroll_view(revision: u64) -> UiViewSnapshot {
        let mut rows = Vec::new();
        for index in 0..40 {
            rows.push(UiNode::Text {
                key: UiKey::new(format!("row{index}")),
                text: format!("Row {index} revision {revision}"),
                style: UiStyle::default(),
            });
        }
        UiViewSnapshot::new(
            UiContributionId::from("test.scroll"),
            UiSlot::Main,
            Some("Scroll".to_owned()),
            UiTree::new(UiNode::Column {
                key: UiKey::new("root"),
                label: None,
                style: UiStyle::default(),
                children: vec![UiNode::Scroll {
                    key: UiKey::new("viewport"),
                    label: None,
                    style: UiStyle::default(),
                    children: rows,
                }],
            }),
        )
    }

    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Scroll Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    fixture.publish(snapshot_for(&instance, 2, vec![scroll_view(1)]));
    let rendered = fixture.render();
    let scroll_key = scoped("test.scroll", "viewport");
    let rect = rendered.keyed(&scroll_key).rect;
    let center_x = rect[0] + rect[2] / 2.0;
    let center_y = rect[1] + rect[3] / 2.0;
    fixture.rune.wheel(center_x, center_y, -240.0);
    for _ in 0..120 {
        let _changed = fixture.rune.frame(1.0 / 60.0);
    }
    let before = match fixture.rune.scroll_offset_f64(&scroll_key) {
        Some((_x, y)) if y > 1.0 => y,
        other => panic!("the shell scroll viewport did not scroll: {other:?}"),
    };

    fixture.publish(snapshot_for(&instance, 3, vec![scroll_view(2)]));
    let _rendered = fixture.render();
    let after = match fixture.rune.scroll_offset_f64(&scroll_key) {
        Some((_x, y)) => y,
        None => panic!("the shell scroll viewport disappeared after refresh"),
    };
    assert!(
        (after - before).abs() < 1.0,
        "the shell scroll offset must survive a snapshot refresh: before {before}, after {after}"
    );
    fixture.shutdown();
}

fn draft_view(
    contribution: &str,
    slot: UiSlot,
    title: Option<&str>,
    status_text: &str,
    prompt_value: &str,
    prompt_token: u64,
    button_token: u64,
) -> UiViewSnapshot {
    UiViewSnapshot::new(
        UiContributionId::from(contribution),
        slot,
        title.map(str::to_owned),
        UiTree::new(UiNode::Column {
            key: UiKey::new("root"),
            label: None,
            style: UiStyle::default(),
            children: vec![
                UiNode::Text {
                    key: UiKey::new("status"),
                    text: status_text.to_owned(),
                    style: UiStyle::default(),
                },
                UiNode::TextInput {
                    key: UiKey::new("prompt"),
                    label: "Prompt".to_owned(),
                    value: Some(prompt_value.to_owned()),
                    placeholder: Some("Write a message".to_owned()),
                    action: UiActionToken::for_test(prompt_token),
                    style: UiStyle::default(),
                },
                UiNode::Button {
                    key: UiKey::new("send"),
                    label: "Send".to_owned(),
                    action: UiActionToken::for_test(button_token),
                    draft_input: None,
                    style: UiStyle::default(),
                },
            ],
        }),
    )
}

#[test]
fn unloaded_contribution_leaves_host_placeholder_and_drops_its_local_state() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Unload Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![
            draft_view(
                "test.app",
                UiSlot::Main,
                Some("Alpha Title"),
                "alpha rev 2",
                "Alpha",
                701,
                702,
            ),
            draft_view(
                "beta.main",
                UiSlot::Main,
                Some("Beta Title"),
                "beta rev 2",
                "Beta",
                711,
                712,
            ),
            draft_view(
                "beta.sidebar",
                UiSlot::Sidebar,
                Some("Sidebar Title"),
                "side rev 2",
                "Side",
                721,
                722,
            ),
        ],
    ));
    let _rendered = fixture.render();
    let alpha_prompt = scoped("test.app", "prompt");
    let beta_prompt = scoped("beta.main", "prompt");

    click(&mut fixture.rune, &beta_prompt);
    let _changed = fixture.rune.frame(0.0);
    fixture.rune.key(KeyEvent {
        key: Key::Text("!".to_owned()),
        mods: Mods::default(),
    });
    let _changed = fixture.rune.frame(0.0);

    click(&mut fixture.rune, &alpha_prompt);
    let _changed = fixture.rune.frame(0.0);
    fixture.rune.key(KeyEvent {
        key: Key::Text("?".to_owned()),
        mods: Mods::default(),
    });
    let _changed = fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.presented_focus_key(),
        Some(alpha_prompt.as_str())
    );
    fixture.rune.key(KeyEvent::from(Key::Enter));
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 1);
    assert_eq!(requests[0].token(), UiActionToken::for_test(701));
    assert_eq!(
        request_value(&requests[0], "value"),
        Some(HostValue::String("Alpha?".to_owned()))
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation_state()
            .pending_action(&alpha_prompt),
        Some(UiActionToken::for_test(701))
    );

    fixture.publish(snapshot_for(
        &instance,
        3,
        vec![
            draft_view(
                "beta.main",
                UiSlot::Main,
                Some("Beta Title"),
                "beta rev 3",
                "Beta",
                731,
                732,
            ),
            draft_view(
                "beta.sidebar",
                UiSlot::Sidebar,
                Some("Sidebar Title"),
                "side rev 3",
                "Side",
                741,
                742,
            ),
        ],
    ));
    let rendered = fixture.render();
    let placeholder_key = "freya-shell:placeholder:main:test.app";
    let placeholder = rendered.keyed(placeholder_key);
    assert_eq!(placeholder.role, "group");
    assert_eq!(placeholder.label.as_deref(), Some("Unavailable view"));
    assert!(!placeholder.focusable);
    assert_eq!(
        rendered
            .keyed("freya-shell:placeholder-text:main:test.app")
            .text
            .as_deref(),
        Some("View unavailable")
    );
    assert!(rendered.maybe("freya:test.app:root").is_none());
    assert!(rendered.maybe("freya:test.app:prompt").is_none());
    assert!(rendered.maybe("freya:test.app:send").is_none());
    assert!(rendered
        .maybe("freya-shell:view-title:main:test.app")
        .is_none());
    assert!(
        !rendered
            .explicit_keys()
            .iter()
            .any(|key| key.starts_with("freya:test.app")),
        "the removed contribution must not keep any package-scoped key"
    );
    let actions_before = fixture.backend.action_requests().len();
    let _click = fixture.rune.try_click(placeholder_key);
    let _changed = fixture.rune.frame(0.0);
    assert_eq!(
        fixture.backend.action_requests().len(),
        actions_before,
        "a host placeholder must not carry a package action handler"
    );

    let main_index = rendered.index_of("freya-shell:slot:main");
    assert_eq!(
        rendered.child_keys(main_index),
        vec![placeholder_key, "freya-shell:view:main:beta.main"],
        "the placeholder keeps a deterministic slot position while live views keep snapshot order"
    );
    let sidebar_index = rendered.index_of("freya-shell:slot:sidebar");
    assert_eq!(
        rendered.child_keys(sidebar_index),
        vec!["freya-shell:view:sidebar:beta.sidebar"]
    );
    assert_eq!(
        rendered.keyed("freya:beta.sidebar:status").text.as_deref(),
        Some("side rev 3")
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation_state()
            .text_input(&beta_prompt)
            .map(|input| input.text().to_owned()),
        Some("Beta!".to_owned()),
        "an unaffected contribution keeps its local draft"
    );
    assert!(
        fixture
            .rune
            .state
            .presentation_state()
            .text_input(&alpha_prompt)
            .is_none(),
        "a removed contribution drops its editor state"
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation_state()
            .pending_action(&alpha_prompt),
        None,
        "a removed contribution drops its pending action guard"
    );
    assert_eq!(
        fixture.rune.presented_focus_key(),
        None,
        "focus must not remain on a removed editor"
    );
    let rendered_again = fixture.render();
    assert_eq!(
        rendered_again.child_keys(rendered_again.index_of("freya-shell:slot:main")),
        vec![placeholder_key, "freya-shell:view:main:beta.main"],
        "placeholder ordering is deterministic across renders"
    );

    fixture.publish(snapshot_for(
        &instance,
        4,
        vec![
            draft_view(
                "test.app",
                UiSlot::Main,
                Some("Alpha Reloaded"),
                "alpha rev 4",
                "Fresh",
                751,
                752,
            ),
            draft_view(
                "beta.main",
                UiSlot::Main,
                Some("Beta Title"),
                "beta rev 4",
                "Beta",
                761,
                762,
            ),
            draft_view(
                "beta.sidebar",
                UiSlot::Sidebar,
                Some("Sidebar Title"),
                "side rev 4",
                "Side",
                771,
                772,
            ),
        ],
    ));
    let rendered = fixture.render();
    assert!(rendered.maybe(placeholder_key).is_none());
    assert_eq!(
        rendered.keyed("freya:test.app:status").text.as_deref(),
        Some("alpha rev 4")
    );
    match fixture
        .rune
        .state
        .presentation_state()
        .text_input(&alpha_prompt)
    {
        Some(input) => {
            assert_eq!(input.text(), "Fresh");
            assert_eq!(input.semantic_value(), Some("Fresh"));
            assert!(!input.is_focused());
        }
        None => panic!("the reloaded contribution must get a fresh editor"),
    }
    assert_eq!(
        fixture
            .rune
            .state
            .presentation_state()
            .text_input(&beta_prompt)
            .map(|input| input.text().to_owned()),
        Some("Beta!".to_owned()),
        "reloading a sibling leaves the unaffected contribution's draft intact"
    );
    click(&mut fixture.rune, &scoped("test.app", "send"));
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 2);
    assert_eq!(requests[1].token(), UiActionToken::for_test(752));
    fixture.shutdown();
}

#[test]
fn stopping_the_app_clears_contributions_placeholders_local_state_and_pending_actions() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Stop Cleanup Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![
            draft_view(
                "test.app",
                UiSlot::Main,
                Some("Alpha"),
                "alpha rev 2",
                "Alpha",
                801,
                802,
            ),
            draft_view(
                "beta.sidebar",
                UiSlot::Sidebar,
                Some("Sidebar"),
                "side rev 2",
                "Side",
                811,
                812,
            ),
        ],
    ));
    let _rendered = fixture.render();
    let alpha_prompt = scoped("test.app", "prompt");
    let beta_prompt = scoped("beta.sidebar", "prompt");
    click(&mut fixture.rune, &alpha_prompt);
    let _changed = fixture.rune.frame(0.0);
    fixture.rune.key(KeyEvent {
        key: Key::Text("!".to_owned()),
        mods: Mods::default(),
    });
    let _changed = fixture.rune.frame(0.0);
    fixture.rune.key(KeyEvent::from(Key::Enter));
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 1);
    assert_eq!(requests[0].token(), UiActionToken::for_test(801));
    assert_eq!(
        fixture
            .rune
            .state
            .presentation_state()
            .pending_action(&alpha_prompt),
        Some(UiActionToken::for_test(801))
    );

    click(&mut fixture.rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Idle && state.presentation().snapshot().is_none()
        }),
        "stopping the app did not clear the shell presentation"
    );
    let rendered = fixture.render();
    for (slot, message) in [
        ("main", "No application running"),
        ("sidebar", "No sidebar content"),
        ("panel", "No panel content"),
        ("status", "No status content"),
    ] {
        assert_eq!(
            rendered
                .keyed(&format!("freya-shell:empty:{slot}"))
                .text
                .as_deref(),
            Some(message)
        );
    }
    assert!(
        rendered
            .explicit_keys()
            .iter()
            .all(|key| !key.starts_with("freya-shell:placeholder")),
        "stopping clears retained contribution placeholders"
    );
    assert!(
        rendered
            .explicit_keys()
            .iter()
            .all(|key| !key.starts_with("freya:")),
        "no package-scoped key may remain after stop"
    );
    let state = fixture.rune.state.presentation_state();
    assert!(state.instance_id().is_none());
    assert_eq!(state.revision(), None);
    assert!(state.text_input(&alpha_prompt).is_none());
    assert!(state.text_input(&beta_prompt).is_none());
    assert_eq!(state.pending_action(&alpha_prompt), None);
    assert_ne!(
        fixture.rune.presented_focus_key(),
        Some(alpha_prompt.as_str())
    );
    assert!(fixture
        .rune
        .presented_focus_key()
        .is_none_or(|key| !key.starts_with("freya:test.app")));
    assert_eq!(fixture.controller.action_queue().pending_len(), 0);
    assert_eq!(fixture.backend.action_requests().len(), 1);

    assert!(fixture.rune.state.launch_app(0).is_ok());
    let second_instance = AppInstanceId::for_test(2);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.active_instance() == Some(&second_instance)
                && state
                    .presentation()
                    .snapshot()
                    .is_some_and(|snapshot| snapshot.revision() == 1)
        }),
        "the second app instance did not start after the first stopped"
    );
    assert_ne!(second_instance, instance);
    let rendered = fixture.render();
    assert!(
        rendered
            .explicit_keys()
            .iter()
            .all(|key| !key.starts_with("freya-shell:placeholder")),
        "a new app instance must not inherit placeholders from the stopped instance"
    );
    assert!(fixture
        .rune
        .state
        .presentation_state()
        .text_input(&alpha_prompt)
        .is_none());
    fixture.shutdown();
}

#[test]
fn rejected_stale_action_surfaces_diagnostic_and_keeps_removed_view_placeholder() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Stale Rejection Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![
            draft_view(
                "test.app",
                UiSlot::Main,
                Some("Alpha"),
                "alpha rev 2",
                "Alpha",
                901,
                902,
            ),
            draft_view(
                "beta.main",
                UiSlot::Main,
                Some("Beta"),
                "beta rev 2",
                "Beta",
                911,
                912,
            ),
        ],
    ));
    let _rendered = fixture.render();
    fixture.publish(snapshot_for(
        &instance,
        3,
        vec![draft_view(
            "beta.main",
            UiSlot::Main,
            Some("Beta"),
            "beta rev 3",
            "Beta",
            921,
            922,
        )],
    ));
    let _rendered = fixture.render();
    let stale_prompt = scoped("test.app", "prompt");

    fixture.backend.set_action_error(Some(RuntimeError::new(
        RuntimeErrorCode::UiActionRejected,
        "stale token",
    )));
    click(&mut fixture.rune, &scoped("beta.main", "send"));
    let _changed = fixture.rune.frame(0.0);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.diagnostics().last().is_some_and(|diagnostic| {
                diagnostic.kind() == BridgeDiagnosticKind::ActionFailed
                    && diagnostic.runtime_code() == Some(RuntimeErrorCode::UiActionRejected)
            })
        }),
        "the stale action rejection did not become a bridge diagnostic"
    );
    let rendered = fixture.render();
    assert!(
        rendered
            .maybe("freya-shell:placeholder:main:test.app")
            .is_some(),
        "a rejected stale action must not resurrect the removed view"
    );
    assert!(rendered.maybe("freya:test.app:root").is_none());
    assert_eq!(
        rendered.keyed("freya:beta.main:status").text.as_deref(),
        Some("beta rev 3")
    );
    assert_eq!(
        fixture
            .rune
            .state
            .presentation()
            .snapshot()
            .map(UiSnapshot::revision),
        Some(3)
    );
    assert!(fixture
        .rune
        .state
        .presentation_state()
        .text_input(&stale_prompt)
        .is_none());
    assert_eq!(
        fixture.rune.state.diagnostics().len(),
        1,
        "stale rejection diagnostics stay bounded"
    );

    fixture.backend.set_action_error(None);
    click(&mut fixture.rune, &scoped("beta.main", "send"));
    let _changed = fixture.rune.frame(0.0);
    let requests = wait_for_action_count(&fixture, 2);
    assert_eq!(requests[1].token(), UiActionToken::for_test(922));
    fixture.shutdown();
}

#[test]
fn multiple_retired_contributions_keep_deterministic_slot_order() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Placeholder Order Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![
            text_view("zeta.main", UiSlot::Main, Some("Zeta"), "zeta"),
            draft_view(
                "test.app",
                UiSlot::Main,
                Some("Alpha"),
                "alpha rev 2",
                "Alpha",
                1001,
                1002,
            ),
            text_view("alpha.main", UiSlot::Main, Some("Alpha Live"), "live"),
            text_view("beta.sidebar", UiSlot::Sidebar, Some("Beta"), "side"),
        ],
    ));
    let _rendered = fixture.render();
    fixture.publish(snapshot_for(
        &instance,
        3,
        vec![
            text_view("alpha.main", UiSlot::Main, Some("Alpha Live"), "live 3"),
            text_view("beta.sidebar", UiSlot::Sidebar, Some("Beta"), "side 3"),
        ],
    ));
    let rendered = fixture.render();
    let main_index = rendered.index_of("freya-shell:slot:main");
    assert_eq!(
        rendered.child_keys(main_index),
        vec![
            "freya-shell:placeholder:main:zeta.main",
            "freya-shell:placeholder:main:test.app",
            "freya-shell:view:main:alpha.main",
        ],
        "retired placeholders keep the removed views' relative slot order before live views"
    );
    let sidebar_index = rendered.index_of("freya-shell:slot:sidebar");
    assert_eq!(
        rendered.child_keys(sidebar_index),
        vec!["freya-shell:view:sidebar:beta.sidebar"]
    );
    let rendered_again = fixture.render();
    assert_eq!(
        rendered_again.child_keys(rendered_again.index_of("freya-shell:slot:main")),
        rendered.child_keys(main_index),
        "placeholder composition is deterministic across identical renders"
    );
    fixture.shutdown();
}

#[test]
fn pending_approval_views_render_host_dialog_and_buttons_submit_nonblocking_decisions() {
    let app = ShellApp::new("Alpha", test_package("examples.approval"));
    let config = launch_config("Approval Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    let first = PendingInteraction::for_test(
        &instance,
        7,
        41,
        "Run shell command",
        Some("Write notes".to_owned()),
    );
    let second = PendingInteraction::for_test(&instance, 8, 42, "Second prompt", None);
    fixture
        .backend
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            1,
            vec![first.clone(), second.clone()],
        ));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.pending_interactions().len() == 2
                && state.presentation().interaction_revision() == 1
        }),
        "pending interaction views did not reach the shell"
    );

    let rendered = fixture.render();
    assert_eq!(rendered.keyed("freya-shell:dialog").role, "dialog");
    assert_eq!(
        rendered.keyed("freya-shell:dialog:title").text.as_deref(),
        Some("Run shell command")
    );
    assert_eq!(
        rendered.keyed("freya-shell:dialog:body").text.as_deref(),
        Some("Write notes")
    );
    assert_eq!(
        rendered.keyed("freya-shell:dialog:count").text.as_deref(),
        Some("2 pending requests")
    );
    assert_eq!(rendered.keyed("freya-shell:dialog:approve").role, "button");
    assert_eq!(rendered.keyed("freya-shell:dialog:deny").role, "button");
    assert_eq!(rendered.keyed("freya-shell:dialog:cancel").role, "button");
    assert!(
        fixture.backend.interaction_responses().is_empty(),
        "rendering a dialog must not answer the request"
    );

    click(&mut fixture.rune, "freya-shell:dialog:approve");
    let _changed = fixture.rune.frame(0.0);
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.interaction_responses()
                == vec![(InteractionToken::for_test(41), ApprovalDecision::Approve)]
        }),
        "clicking approve did not submit the opaque token to the bridge"
    );

    fixture
        .backend
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            2,
            vec![second.clone()],
        ));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.pending_interactions().len() == 1
                && state.presentation().interaction_revision() == 2
        }),
        "the resolved request did not disappear from the dialog"
    );
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:dialog:title").text.as_deref(),
        Some("Second prompt")
    );
    assert!(
        rendered.maybe("freya-shell:dialog:body").is_none(),
        "a request without a body omits the body element"
    );
    assert!(
        rendered.maybe("freya-shell:dialog:count").is_none(),
        "a single pending request omits the pending count"
    );

    click(&mut fixture.rune, "freya-shell:dialog:deny");
    let _changed = fixture.rune.frame(0.0);
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.interaction_responses()
                == vec![
                    (InteractionToken::for_test(41), ApprovalDecision::Approve),
                    (InteractionToken::for_test(42), ApprovalDecision::Deny),
                ]
        }),
        "clicking deny did not submit the second opaque token"
    );

    fixture
        .backend
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            3,
            Vec::new(),
        ));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.pending_interactions().is_empty()
                && state.presentation().interaction_revision() == 3
        }),
        "the resolved pending table did not clear the dialog"
    );
    let rendered = fixture.render();
    assert!(
        rendered.maybe("freya-shell:dialog").is_none(),
        "no dialog element remains without a pending interaction"
    );
    fixture.shutdown();
}

#[test]
fn approval_dialog_is_modal_traps_focus_and_guards_duplicate_resolutions() {
    let app = ShellApp::new("Alpha", test_package("examples.modal"));
    let config = launch_config("Modal Approval Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    let first = PendingInteraction::for_test(
        &instance,
        5,
        51,
        "Approve action",
        Some("Run it?".to_owned()),
    );
    fixture
        .backend
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            1,
            vec![first],
        ));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.pending_interactions().len() == 1
        }),
        "the pending interaction did not reach the shell"
    );
    let rendered = fixture.render();
    assert_eq!(
        fixture.rune.presented_focus_key(),
        Some("freya-shell:dialog:approve"),
        "the modal dialog must take initial focus on its primary action button"
    );
    assert!(
        rendered.keyed("freya-shell:stop").inert,
        "background controls must be inert while the dialog is open"
    );
    let a11y = fixture.rune.accessibility_tree();
    let dialog = a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Dialog, "Approve action");
    assert!(
        dialog.is_modal(),
        "the dialog must expose accessibility modal state"
    );
    assert!(
        a11y.nodes.iter().all(|(_, node)| {
            !(node.role() == A11yRole::Button && node.label() == Some("Stop application"))
        }),
        "background controls must leave the accessibility tree while the dialog is open"
    );

    // Tab stays trapped inside the dialog, and the background stop control
    // cannot be activated while an approval is pending.
    fixture.rune.key(KeyEvent::from(Key::Tab));
    let _changed = fixture.rune.frame(0.0);
    assert!(
        fixture
            .rune
            .presented_focus_key()
            .is_some_and(|key| key.starts_with("freya-shell:dialog:")),
        "keyboard focus must stay inside the modal approval dialog"
    );
    let _click = fixture.rune.try_click("freya-shell:stop");
    let _changed = fixture.rune.frame(0.0);
    assert!(
        fixture.backend.stop_requests().is_empty(),
        "clicking background chrome must not dismiss or activate behind the modal dialog"
    );
    assert_eq!(
        fixture.rune.state.status(),
        &BridgeStatus::Running(instance.clone())
    );

    // Two rapid presses for the same token enqueue only one resolution.
    click(&mut fixture.rune, "freya-shell:dialog:approve");
    let _click = fixture.rune.try_click("freya-shell:dialog:approve");
    let _changed = fixture.rune.frame(0.0);
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.interaction_responses().len() == 1
        }),
        "the first approve press did not reach the bridge"
    );
    assert_eq!(
        fixture.backend.interaction_responses(),
        vec![(InteractionToken::for_test(51), ApprovalDecision::Approve)]
    );
    let rendered = fixture.render();
    assert!(rendered.keyed("freya-shell:dialog:approve").disabled);
    assert!(fixture.rune.state.diagnostics().is_empty());

    // A newer pending snapshot clears the resolution guard and resolves the
    // next request normally.
    let second = PendingInteraction::for_test(&instance, 6, 52, "Second approval", None);
    fixture
        .backend
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            2,
            vec![second],
        ));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.pending_interactions().len() == 1
                && state.presentation().interaction_revision() == 2
                && !state
                    .presentation()
                    .interaction_resolution_pending(InteractionToken::for_test(51))
        }),
        "the next pending snapshot did not clear the previous resolution guard"
    );
    let rendered = fixture.render();
    assert!(!rendered.keyed("freya-shell:dialog:approve").disabled);
    click(&mut fixture.rune, "freya-shell:dialog:deny");
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.interaction_responses().len() == 2
        }),
        "the next pending request must remain resolvable"
    );
    assert_eq!(
        fixture.backend.interaction_responses()[1],
        (InteractionToken::for_test(52), ApprovalDecision::Deny)
    );
    fixture
        .backend
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            3,
            Vec::new(),
        ));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.pending_interactions().is_empty()
        }),
        "resolving the dialog did not clear it"
    );
    assert!(
        fixture.render().maybe("freya-shell:dialog").is_none(),
        "the modal dialog must disappear after resolution"
    );
    fixture.shutdown();
}

#[test]
fn slow_ui_action_does_not_block_watches_commands_runs_or_interactions() {
    let app = ShellApp::new("Alpha", test_package("examples.slow"));
    let config = launch_config("Slow Action Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![button_view(
            "test.app",
            UiSlot::Main,
            Some("Test App"),
            "ready",
            "Send",
            701,
        )],
    ));
    let _rendered = fixture.render();
    let action_gate = Gate::default();
    fixture.backend.set_action_gate(Some(action_gate.clone()));
    click(&mut fixture.rune, MAIN_BUTTON_KEY);
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.action_requests().len() == 1
        }),
        "the slow action did not start"
    );

    // Snapshot watch updates still apply while the action is in flight.
    fixture.publish(snapshot_for(
        &instance,
        3,
        vec![button_view(
            "test.app",
            UiSlot::Main,
            Some("Test App"),
            "watched",
            "Send",
            702,
        )],
    ));
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed(MAIN_TEXT_KEY).text.as_deref(),
        Some("watched")
    );

    // Run commands are forwarded while the action is still gated.
    expect_shell_ok(fixture.rune.state.start_run("shared", HostValue::Null));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.run().is_some() && fixture.backend.run_starts().len() == 1
        }),
        "starting a run did not complete while a UI action was in flight"
    );
    expect_shell_ok(
        fixture
            .rune
            .state
            .steer_run(HostValue::String("steer".to_owned())),
    );
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.run_steers().len() == 1
        }),
        "steering a run did not complete while a UI action was in flight"
    );
    expect_shell_ok(fixture.rune.state.cancel_run());
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.run_cancels().len() == 1
        }),
        "cancelling a run did not complete while a UI action was in flight"
    );

    // Pending interactions are observed and resolved through the modal dialog
    // while the same action remains gated.
    let pending = PendingInteraction::for_test(&instance, 3, 801, "Resolve while slow", None);
    fixture
        .backend
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            1,
            vec![pending],
        ));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.pending_interactions().len() == 1
        }),
        "the pending interaction did not reach the shell during a slow action"
    );
    let _rendered = fixture.render();
    click(&mut fixture.rune, "freya-shell:dialog:approve");
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.interaction_responses().len() == 1
        }),
        "resolve_interaction did not complete while a UI action was in flight"
    );
    assert_eq!(
        fixture.backend.action_requests().len(),
        1,
        "only one action may be in flight and no duplicate action executes"
    );

    // Stop reaches the bridge and returns to idle even while the action future
    // is still pending; opening the gate later must not resurrect the stopped
    // instance or publish a stale diagnostic.
    expect_shell_ok(fixture.rune.state.stop_app());
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Idle
                && state.presentation().snapshot().is_none()
                && state.run().is_none()
        }),
        "stop did not complete while a UI action was in flight"
    );
    action_gate.open();
    for _ in 0..10 {
        let _changed = fixture.rune.frame(0.0);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        fixture.rune.state.status(),
        &BridgeStatus::Idle,
        "a late action completion after stop must be fenced"
    );
    assert!(fixture.rune.state.diagnostics().is_empty());
    fixture.shutdown();
}

fn expect_shell_ok<T>(result: Result<T, ShellRequestError>) {
    if let Err(error) = result {
        panic!("shell request failed: {error}");
    }
}

#[test]
fn rejected_approval_resolution_records_a_diagnostic_and_keeps_the_dialog() {
    let app = ShellApp::new("Alpha", test_package("examples.rejected"));
    let config = launch_config("Rejected Approval", UiAppearance::Dark, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    let pending = PendingInteraction::for_test(&instance, 9, 73, "Delete file", None);
    fixture
        .backend
        .publish_interactions(PendingInteractionSnapshot::for_test(
            instance.clone(),
            1,
            vec![pending],
        ));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.pending_interactions().len() == 1
                && state.presentation().interaction_revision() == 1
        }),
        "pending interaction did not reach the shell"
    );
    fixture
        .backend
        .set_interaction_error(Some(RuntimeError::new(
            RuntimeErrorCode::InteractionRejected,
            "token was rejected",
        )));

    click(&mut fixture.rune, "freya-shell:dialog:cancel");
    let _changed = fixture.rune.frame(0.0);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.diagnostics().last().is_some_and(|diagnostic| {
                diagnostic.kind() == BridgeDiagnosticKind::InteractionFailed
                    && diagnostic.runtime_code() == Some(RuntimeErrorCode::InteractionRejected)
            })
        }),
        "a rejected resolution did not surface an interaction diagnostic"
    );
    assert_eq!(
        fixture.rune.state.active_instance(),
        Some(&instance),
        "a rejected token must not tear down the active app"
    );
    assert_eq!(
        fixture.rune.state.pending_interactions().len(),
        1,
        "a rejected answer leaves the delivered pending view intact"
    );
    assert!(
        fixture.render().maybe("freya-shell:dialog").is_some(),
        "the dialog stays visible until the runtime publishes a new pending table"
    );
    fixture.shutdown();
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

fn start_fixture_run(fixture: &mut Fixture, instance: &AppInstanceId, command: &str) -> RunId {
    assert!(fixture
        .rune
        .state
        .start_run(command, HostValue::Null)
        .is_ok());
    let expected = RunId::for_test(1);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state
                .run()
                .is_some_and(|run| run.instance_id() == instance && run.run_id() == &expected)
        }),
        "the fake run did not reach the shell"
    );
    expected
}

fn type_into(runtime: &mut RuneRuntime<ShellState>, key: &str, text: &str) {
    click(runtime, key);
    let _changed = runtime.frame(0.0);
    runtime.key(KeyEvent {
        key: Key::Text(text.to_owned()),
        mods: Mods::default(),
    });
    let _changed = runtime.frame(0.0);
}

#[test]
fn shell_run_controls_render_state_events_lag_and_stream_text() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Run Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    let rendered = fixture.render();

    let run_region = rendered.keyed("freya-shell:run");
    assert_eq!(run_region.role, "region");
    assert_eq!(run_region.label.as_deref(), Some("Run controls"));
    assert_eq!(
        rendered.keyed("freya-shell:run:status").text.as_deref(),
        Some("No active run")
    );
    assert_eq!(
        rendered.keyed("freya-shell:run:lag").text.as_deref(),
        Some("Dropped events: 0")
    );
    assert_eq!(
        rendered.keyed("freya-shell:run:stream").text.as_deref(),
        Some("No stream output")
    );
    assert!(rendered.keyed("freya-shell:run:cancel").disabled);
    assert!(rendered.keyed("freya-shell:run:steer-input").disabled);
    assert!(rendered.keyed("freya-shell:run:start").disabled);
    assert!(!rendered.keyed("freya-shell:run:command-input").disabled);

    type_into(&mut fixture.rune, "freya-shell:run:command-input", "chat");
    let rendered = fixture.render();
    assert_eq!(fixture.rune.state.run_command_draft(), "chat");
    assert!(!rendered.keyed("freya-shell:run:start").disabled);
    click(&mut fixture.rune, "freya-shell:run:start");
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.run_starts()
                == vec![(instance.clone(), "chat".to_owned(), HostValue::Null)]
        }),
        "the start run button did not enqueue the bounded run command"
    );
    let run = RunId::for_test(1);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state
                .run()
                .is_some_and(|presented| presented.run_id() == &run)
        }),
        "the started run did not reach the shell"
    );
    assert_eq!(fixture.rune.state.run_command_draft(), "");
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:run:status").text.as_deref(),
        Some(format!("Run {}: running", run.as_str()).as_str())
    );
    assert!(!rendered.keyed("freya-shell:run:steer-input").disabled);
    assert!(!rendered.keyed("freya-shell:run:cancel").disabled);
    assert!(rendered.keyed("freya-shell:run:start").disabled);

    let backend = fixture.backend.clone();
    backend.publish_run_event(
        &run,
        run_event(&instance, &run, 1, RunEventKind::State(RunState::Running)),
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
        run_event(&instance, &run, 7, RunEventKind::State(RunState::Completed)),
    );
    backend.publish_run_outcome(&run, Ok(RunEventStreamOutcome::Closed));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.run().is_some_and(|run| {
                run.is_closed()
                    && run.state() == RunState::Completed
                    && run.events().len() == 5
                    && run.lagged_sequences() == 2
            })
        }),
        "the run events did not reach the shell"
    );
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:run:status").text.as_deref(),
        Some(format!("Run {}: completed (closed)", run.as_str()).as_str())
    );
    assert_eq!(
        rendered.keyed("freya-shell:run:lag").text.as_deref(),
        Some("Dropped events: 2")
    );
    assert_eq!(
        rendered.keyed("freya-shell:run:stream").text.as_deref(),
        Some("hello")
    );
    assert_eq!(
        rendered.keyed("freya-shell:run:event:2").text.as_deref(),
        Some("stream output: hel")
    );
    assert_eq!(
        rendered.keyed("freya-shell:run:event:4").text.as_deref(),
        Some("tool search: indexed")
    );
    assert_eq!(
        rendered.keyed("freya-shell:run:event:7").text.as_deref(),
        Some("state: completed")
    );
    assert!(rendered.keyed("freya-shell:run:steer-input").disabled);
    assert!(rendered.keyed("freya-shell:run:cancel").disabled);
    assert!(!rendered.keyed("freya-shell:run:command-input").disabled);

    let a11y = fixture.rune.accessibility_tree();
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Region, "Run controls");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::TextInput, "Run command");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::TextInput, "Steer input");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Button, "Start run");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Button, "Send steer");
    a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Button, "Cancel run");

    click(&mut fixture.rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Idle && state.run().is_none()
        }),
        "stopping the app did not clear the run presentation"
    );
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:run:status").text.as_deref(),
        Some("No active run")
    );
    assert_eq!(
        rendered.keyed("freya-shell:run:stream").text.as_deref(),
        Some("No stream output")
    );
    assert!(rendered.maybe("freya-shell:run:event:2").is_none());
    fixture.shutdown();
}

#[test]
fn shell_run_steer_input_submits_bounded_drafts_and_clears_on_submit_and_stop() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Steer Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    let run = start_fixture_run(&mut fixture, &instance, "run");
    let _rendered = fixture.render();

    assert_eq!(
        fixture.rune.state.submit_run_steer(),
        Err(ShellRequestError::InvalidRunRequest),
        "an empty steer draft must not be submitted"
    );
    type_into(
        &mut fixture.rune,
        "freya-shell:run:steer-input",
        "focus on tests",
    );
    assert_eq!(fixture.rune.state.run_steer_draft(), "focus on tests");
    let rendered = fixture.render();
    assert!(!rendered.keyed("freya-shell:run:steer-send").disabled);
    click(&mut fixture.rune, "freya-shell:run:steer-send");
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.run_steers().len() == 1
        }),
        "the send steer button did not enqueue the bounded steer command"
    );
    let request = &fixture.backend.run_steers()[0];
    assert_eq!(request.run_id(), &run);
    assert_eq!(
        request.input(),
        &HostValue::String("focus on tests".to_owned())
    );
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.run_steer_draft().is_empty()
                && state
                    .run()
                    .and_then(|run| run.last_steer_sequence())
                    .is_some()
        }),
        "an accepted steer clears the draft and records the receipt"
    );

    type_into(
        &mut fixture.rune,
        "freya-shell:run:steer-input",
        "more tests",
    );
    fixture.rune.key(KeyEvent::from(Key::Enter));
    let _changed = fixture.rune.frame(0.0);
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.run_steers().len() == 2
        }),
        "Enter on the steer input did not submit the draft"
    );
    assert_eq!(
        fixture.backend.run_steers()[1].input(),
        &HostValue::String("more tests".to_owned())
    );
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.run_steer_draft().is_empty()
        }),
        "submitting with Enter clears the steer draft"
    );

    // A rejected runtime steer keeps the run active and records a diagnostic;
    // the typed draft stays in the editor so it can be corrected and retried.
    fixture.backend.set_run_steer_error(Some(RuntimeError::new(
        RuntimeErrorCode::RunInputRejected,
        "the steer input queue is full",
    )));
    type_into(&mut fixture.rune, "freya-shell:run:steer-input", "queued");
    click(&mut fixture.rune, "freya-shell:run:steer-send");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.run_steer_draft() == "queued"
                && state.diagnostics().last().is_some_and(|diagnostic| {
                    diagnostic.kind() == BridgeDiagnosticKind::RunSteerFailed
                        && diagnostic.runtime_code() == Some(RuntimeErrorCode::RunInputRejected)
                })
        }),
        "the runtime steer rejection did not surface as a diagnostic or lost the draft"
    );
    assert_eq!(
        fixture.rune.state.run().map(|run| run.run_id().clone()),
        Some(run)
    );

    // Stopping clears the retained run, draft text and focused run editor.
    assert_eq!(fixture.rune.state.run_steer_draft(), "queued");
    match fixture.rune.state.stop_app() {
        Ok(()) => {}
        Err(error) => panic!("stop submission failed: {error}"),
    }
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Idle
                && state.run().is_none()
                && state.run_steer_draft().is_empty()
        }),
        "stopping did not clear the run and steer draft"
    );
    let _changed = fixture.rune.frame(0.0);
    assert_ne!(
        fixture.rune.presented_focus_key(),
        Some("freya-shell:run:steer-input")
    );
    fixture.shutdown();
}

#[test]
fn run_drafts_are_bounded_retained_on_rejection_and_cleared_on_acceptance() {
    use crate::run::{MAX_RUN_COMMAND_NAME_BYTES, MAX_RUN_STEER_INPUT_BYTES};

    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Run Drafts Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    // Typing past the command byte cap is prevented by the host editor.
    type_into(
        &mut fixture.rune,
        "freya-shell:run:command-input",
        &"x".repeat(MAX_RUN_COMMAND_NAME_BYTES + 16),
    );
    assert_eq!(
        fixture.rune.state.run_command_draft().len(),
        MAX_RUN_COMMAND_NAME_BYTES,
        "the run command editor must cap typed input at the host byte bound"
    );
    let edit = fixture.rune.state.run_command_edit_mut();
    edit.replace_text("chat");
    let _changed = fixture.rune.frame(0.0);

    fixture.backend.set_run_start_error(Some(RuntimeError::new(
        RuntimeErrorCode::InvalidArgument,
        "the app command is not registered",
    )));
    click(&mut fixture.rune, "freya-shell:run:start");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.run_command_draft() == "chat"
                && state.diagnostics().last().is_some_and(|diagnostic| {
                    diagnostic.kind() == BridgeDiagnosticKind::RunStartFailed
                })
        }),
        "a rejected run start must keep the typed command draft"
    );
    fixture.backend.set_run_start_error(None);
    click(&mut fixture.rune, "freya-shell:run:start");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.run_command_draft().is_empty() && state.run().is_some()
        }),
        "an accepted run start must clear the command draft"
    );
    assert_eq!(
        fixture.backend.run_starts(),
        vec![(instance, "chat".to_owned(), HostValue::Null)]
    );

    // Steer drafts are capped on UTF-8 byte boundaries while typing.
    type_into(
        &mut fixture.rune,
        "freya-shell:run:steer-input",
        &"\u{00e9}".repeat(MAX_RUN_STEER_INPUT_BYTES / 2 + 8),
    );
    let steered = fixture.rune.state.run_steer_draft().to_owned();
    assert!(
        steered.len() <= MAX_RUN_STEER_INPUT_BYTES && steered.is_char_boundary(steered.len()),
        "the steer editor must truncate oversized multi-byte typing to a UTF-8 byte boundary"
    );
    assert_eq!(
        steered.len() % 2,
        0,
        "two-byte characters remain on a character boundary"
    );

    // A programmatic oversized draft is rejected locally without enqueuing a
    // command and stays in the editor for correction.
    let oversized = "y".repeat(MAX_RUN_STEER_INPUT_BYTES + 4);
    let edit = fixture.rune.state.run_steer_edit_mut();
    edit.replace_text(oversized.clone());
    let _changed = fixture.rune.frame(0.0);
    assert_eq!(
        fixture.rune.state.submit_run_steer(),
        Err(ShellRequestError::InvalidRunRequest)
    );
    assert_eq!(fixture.rune.state.run_steer_draft(), oversized);
    assert!(
        fixture.backend.run_steers().is_empty(),
        "an oversized steer draft must not enqueue a command"
    );
    fixture.shutdown();
}

#[test]
fn shell_run_cancel_button_forwards_active_run_and_is_safe_when_idle() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Cancel Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let _rendered = fixture.render();
    assert_eq!(fixture.rune.state.cancel_run(), Ok(()));
    assert!(fixture.backend.run_cancels().is_empty());

    let instance = fixture.start();
    let run = start_fixture_run(&mut fixture, &instance, "run");
    let _rendered = fixture.render();
    click(&mut fixture.rune, "freya-shell:run:cancel");
    assert!(
        wait_until(Duration::from_secs(10), || {
            fixture.backend.run_cancels() == vec![run.clone()]
        }),
        "the cancel run button did not enqueue the bounded cancel command"
    );
    let backend = fixture.backend.clone();
    backend.publish_run_event(
        &run,
        run_event(
            &instance,
            &run,
            2,
            RunEventKind::State(RunState::Cancelling),
        ),
    );
    backend.publish_run_event(
        &run,
        run_event(&instance, &run, 3, RunEventKind::State(RunState::Cancelled)),
    );
    backend.publish_run_outcome(&run, Ok(RunEventStreamOutcome::Closed));
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state
                .run()
                .is_some_and(|run| run.state() == RunState::Cancelled && run.is_closed())
        }),
        "the cancelled terminal events did not reach the shell"
    );
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:run:status").text.as_deref(),
        Some(format!("Run {}: cancelled (closed)", run.as_str()).as_str())
    );
    assert!(rendered.keyed("freya-shell:run:cancel").disabled);
    // Clicking the disabled cancel control after the run closed is a no-op.
    let _click = fixture.rune.try_click("freya-shell:run:cancel");
    let _changed = fixture.rune.frame(0.0);
    assert_eq!(fixture.backend.run_cancels(), vec![run]);
    assert_eq!(fixture.rune.state.cancel_run(), Ok(()));
    fixture.shutdown();
}

#[test]
fn shell_run_request_errors_report_unavailable_invalid_and_closed() {
    let config = ShellConfig::default();
    let backend = Arc::new(TestBackend::default());
    let driver: Arc<dyn BridgeDriver> = Arc::new(TestDriver { backend });
    let shell = match RuneShell::with_driver(driver, config, BridgeConfig::default()) {
        Ok(shell) => shell,
        Err(error) => panic!("failed to build shell: {error}"),
    };
    let controller = shell.controller();
    let mut rune = shell.headless_runtime(Env::new(false, 1.0));
    let _ = rune.frame(0.0);
    assert_eq!(
        rune.state.start_run("run", HostValue::Null),
        Err(ShellRequestError::Unavailable)
    );
    assert_eq!(
        rune.state.steer_run(HostValue::String("focus".to_owned())),
        Err(ShellRequestError::Unavailable)
    );
    assert_eq!(rune.state.cancel_run(), Ok(()));

    let instance = AppInstanceId::for_test(1);
    let run = RunId::for_test(1);
    assert_eq!(
        rune.state.start_run("", HostValue::Null),
        Err(ShellRequestError::Unavailable)
    );
    controller.shutdown();
    assert_eq!(
        controller.start_run(instance.clone(), "run".to_owned(), HostValue::Null),
        Err(BridgeSubmitError::Closed)
    );
    assert_eq!(
        controller.steer_run(instance.clone(), run.clone(), HostValue::Null),
        Err(BridgeSubmitError::Closed)
    );
    assert_eq!(
        controller.cancel_run(instance, run),
        Err(BridgeSubmitError::Closed)
    );
    assert_eq!(rune.state.cancel_run(), Ok(()));

    let detached = ShellState::new(
        ShellConfig::default()
            .with_app(ShellApp::new("Detached", test_package("examples.detached"))),
        Rc::new(std::cell::OnceCell::new()),
    );
    assert_eq!(
        detached.start_run("run", HostValue::Null),
        Err(ShellRequestError::Unavailable)
    );
    assert_eq!(
        detached.steer_run(HostValue::String("focus".to_owned())),
        Err(ShellRequestError::Unavailable)
    );
    assert_eq!(detached.cancel_run(), Err(ShellRequestError::Unavailable));
}

#[test]
fn shell_run_start_failure_surfaces_diagnostic_in_host_status() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Run Failure Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();
    fixture.backend.set_run_start_error(Some(RuntimeError::new(
        RuntimeErrorCode::InvalidArgument,
        "the app command is not registered",
    )));
    assert!(fixture
        .rune
        .state
        .start_run("missing", HostValue::Null)
        .is_ok());
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.run().is_none()
                && state.diagnostics().last().is_some_and(|diagnostic| {
                    diagnostic.kind() == BridgeDiagnosticKind::RunStartFailed
                        && diagnostic.runtime_code() == Some(RuntimeErrorCode::InvalidArgument)
                })
        }),
        "the run start failure diagnostic did not reach the shell"
    );
    assert!(fixture.backend.run_starts().is_empty());
    let rendered = fixture.render();
    assert_eq!(
        rendered.keyed("freya-shell:run:status").text.as_deref(),
        Some("No active run")
    );
    assert_eq!(
        rendered.keyed("freya-shell:diagnostic").text.as_deref(),
        Some("Run start failed: the app command is not registered")
    );
    assert_eq!(
        fixture.rune.state.active_instance(),
        Some(&instance),
        "a failed run start must not stop the active app instance"
    );
    fixture.shutdown();
}

#[test]
fn image_views_render_owned_assets_in_slots_and_clear_on_unload_and_stop() {
    let app = ShellApp::new("Alpha", test_package("test.app"));
    let config = launch_config("Image Shell", UiAppearance::Light, vec![app]);
    let mut fixture = Fixture::new(config);
    let instance = fixture.start();

    let asset_id = UiAssetId::for_test(77);
    let pixels = match UiAssetPixels::from_rgba(2, 2, vec![7; 16]) {
        Ok(pixels) => pixels,
        Err(error) => panic!("test pixels must be valid: {error}"),
    };
    let tree = UiTree::new(UiNode::Column {
        key: UiKey::new("root"),
        label: Some("Image view".to_owned()),
        style: UiStyle::default(),
        children: vec![UiNode::Image {
            key: UiKey::new("logo"),
            label: Some("Logo".to_owned()),
            asset: asset_id,
            style: UiStyle::default(),
        }],
    })
    .with_test_asset(UiAsset::from_pixels(asset_id, pixels));
    fixture.publish(snapshot_for(
        &instance,
        2,
        vec![image_view("test.app", UiSlot::Main, Some("Image"), tree)],
    ));
    let rendered = fixture.render();
    let logo = rendered.keyed(&scoped("test.app", "logo"));
    assert_eq!(logo.role, "image");
    assert_eq!(logo.label.as_deref(), Some("Logo"));
    assert_eq!(logo.rect[2], 2.0);
    assert_eq!(logo.rect[3], 2.0);

    fixture.publish(snapshot_for(
        &instance,
        3,
        vec![text_view(
            "other.sidebar",
            UiSlot::Sidebar,
            Some("Other"),
            "still live",
        )],
    ));
    let rendered = fixture.render();
    assert!(
        rendered.maybe(&scoped("test.app", "logo")).is_none(),
        "unloading the image contribution removes its package-scoped image element"
    );
    let placeholder = rendered.keyed("freya-shell:placeholder:main:test.app");
    assert_eq!(placeholder.role, "group");
    assert_eq!(placeholder.label.as_deref(), Some("Unavailable view"));

    click(&mut fixture.rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(10), |state| {
            state.status() == &BridgeStatus::Idle && state.presentation().snapshot().is_none()
        }),
        "stopping the app did not clear the shell presentation"
    );
    let rendered = fixture.render();
    assert!(
        rendered
            .maybe("freya-shell:placeholder:main:test.app")
            .is_none(),
        "stopping clears the retained image placeholder"
    );
    assert!(
        rendered
            .explicit_keys()
            .iter()
            .all(|key| !key.starts_with("freya:test.app")),
        "no package-scoped image key may remain after stop"
    );
    fixture.shutdown();
}
