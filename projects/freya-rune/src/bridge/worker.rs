//! The single background command thread and latest-wins UI outbox.

use std::collections::VecDeque;
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, JoinHandle};

use freya_runtime::{
    AppInstanceId, ApprovalDecision, HostValue, InteractionResponse, InteractionToken, LuaPackage,
    PendingInteractionSnapshot, RunEventKind, RunEventSequence, RunEventStreamOutcome, RunId,
    RunState, RunSteerReceipt, RunSteerRequest, RuntimeError, RuntimeErrorCode, UiActionRequest,
    UiActionToken, UiSnapshot,
};
use rune::AppHandle;

use super::{
    ActionScope, ActionSettlement, BridgeDiagnostic, BridgeDriver, BridgeFuture, BridgeStartError,
    BridgeStatus, BridgeUiState, InteractionUpdate, PresentationUpdate, RunUpdate, SnapshotUpdate,
    UiActionQueue, MAX_BRIDGE_DIAGNOSTICS,
};
use crate::run::{
    append_bounded_stream_text, validate_run_command, validate_run_input, RunEventEntry,
    RunEventView, MAX_RUN_PRESENTED_EVENTS,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Shared shutdown flag and command-thread wake handle.
#[derive(Default)]
pub(super) struct WakeState {
    thread: Mutex<Option<thread::Thread>>,
    shutdown: AtomicBool,
}

impl WakeState {
    pub(super) fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    pub(super) fn wake(&self) {
        let thread = { lock(&self.thread).clone() };
        if let Some(thread) = thread {
            thread.unpark();
        }
    }

    pub(super) fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.wake();
    }

    fn set_current_thread(&self) {
        *lock(&self.thread) = Some(thread::current());
    }
}

pub(super) enum BridgeCommand {
    Start {
        app: LuaPackage,
        plugins: Vec<LuaPackage>,
    },
    Stop,
    ResolveInteraction {
        instance: AppInstanceId,
        token: InteractionToken,
        decision: ApprovalDecision,
    },
    StartRun {
        instance: AppInstanceId,
        command: String,
        input: HostValue,
    },
    SteerRun {
        instance: AppInstanceId,
        run: RunId,
        input: HostValue,
    },
    CancelRun {
        instance: AppInstanceId,
        run: RunId,
    },
}

/// Wakes the parked command thread from a future waker without a second runtime.
struct ThreadWaker(thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Latest-wins outbox drained inside an `AppHandle::update_if` closure.
#[derive(Default)]
struct BridgeOutbox {
    status: Option<BridgeStatus>,
    snapshot: SnapshotUpdate,
    interactions: InteractionUpdate,
    run: RunUpdate,
    diagnostics: VecDeque<BridgeDiagnostic>,
    settled_actions: Vec<ActionSettlement>,
    scheduled: bool,
}

impl BridgeOutbox {
    fn set_starting(&mut self) {
        self.status = Some(BridgeStatus::Starting);
        self.snapshot = SnapshotUpdate::Clear;
        self.interactions = InteractionUpdate::Clear;
        self.run = RunUpdate::Clear;
    }

    fn set_running(&mut self, instance: AppInstanceId, snapshot: Option<UiSnapshot>) {
        self.status = Some(BridgeStatus::Running(instance));
        match snapshot {
            Some(snapshot) => self.set_snapshot(snapshot),
            None => self.snapshot = SnapshotUpdate::Clear,
        }
    }
    fn set_stopping(&mut self, instance: AppInstanceId) {
        self.status = Some(BridgeStatus::Stopping(instance));
        self.snapshot = SnapshotUpdate::Clear;
        self.interactions = InteractionUpdate::Clear;
        self.run = RunUpdate::Clear;
    }

    fn set_idle(&mut self) {
        self.status = Some(BridgeStatus::Idle);
        self.snapshot = SnapshotUpdate::Clear;
        self.interactions = InteractionUpdate::Clear;
        self.run = RunUpdate::Clear;
    }

    fn clear_run(&mut self) {
        self.run = RunUpdate::Clear;
    }

    fn start_run(&mut self, instance: AppInstanceId, run_id: RunId) {
        self.run = RunUpdate::Start {
            instance,
            run_id,
            state: RunState::Running,
            events: Vec::new(),
            stream_text: String::new(),
            lagged: 0,
            closed: false,
            receipt: None,
        };
    }

    fn apply_run(&mut self, instance: AppInstanceId, run_id: RunId, delta: RunDelta) {
        let RunDelta {
            state,
            entries,
            lagged_add,
            closed,
            receipt,
        } = delta;
        let mut events = Vec::with_capacity(entries.len());
        let mut stream_text = String::new();
        for entry in entries {
            let (view, text) = entry.into_parts();
            push_bounded_view(&mut events, view);
            if let Some(text) = text {
                let _changed = append_bounded_stream_text(&mut stream_text, &text);
            }
        }
        match &mut self.run {
            RunUpdate::Start {
                instance: current_instance,
                run_id: current_run,
                state: current_state,
                events: current_events,
                stream_text: current_text,
                lagged: current_lagged,
                closed: current_closed,
                receipt: current_receipt,
            } if current_instance == &instance && current_run == &run_id => {
                if let Some(state) = state {
                    *current_state = state;
                }
                for event in events {
                    push_bounded_view(current_events, event);
                }
                let _changed = append_bounded_stream_text(current_text, &stream_text);
                *current_lagged = current_lagged.saturating_add(lagged_add);
                *current_closed |= closed;
                if receipt.is_some() {
                    *current_receipt = receipt;
                }
            }
            RunUpdate::Apply {
                instance: current_instance,
                run_id: current_run,
                state: current_state,
                events: current_events,
                stream_text: current_text,
                lagged_add: current_lagged,
                closed: current_closed,
                receipt: current_receipt,
            } if current_instance == &instance && current_run == &run_id => {
                if let Some(state) = state {
                    *current_state = Some(state);
                }
                for event in events {
                    push_bounded_view(current_events, event);
                }
                let _changed = append_bounded_stream_text(current_text, &stream_text);
                *current_lagged = current_lagged.saturating_add(lagged_add);
                *current_closed |= closed;
                if receipt.is_some() {
                    *current_receipt = receipt;
                }
            }
            _ => {
                self.run = RunUpdate::Apply {
                    instance,
                    run_id,
                    state,
                    events,
                    stream_text,
                    lagged_add,
                    closed,
                    receipt,
                };
            }
        }
    }

    fn set_interactions(&mut self, snapshot: PendingInteractionSnapshot) {
        self.interactions = InteractionUpdate::Set(snapshot);
    }

    fn set_snapshot(&mut self, snapshot: UiSnapshot) {
        if let SnapshotUpdate::Set(pending) = &self.snapshot {
            if pending.instance_id() == snapshot.instance_id()
                && pending.revision() >= snapshot.revision()
            {
                return;
            }
        }
        self.snapshot = SnapshotUpdate::Set(snapshot);
    }

    fn push_diagnostic(&mut self, diagnostic: BridgeDiagnostic) {
        if self.diagnostics.len() == MAX_BRIDGE_DIAGNOSTICS {
            let _dropped = self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(diagnostic);
    }

    fn push_settled_action(&mut self, token: UiActionToken, succeeded: bool) {
        self.settled_actions
            .push(ActionSettlement { token, succeeded });
    }

    fn drain(&mut self) -> PresentationUpdate {
        self.scheduled = false;
        PresentationUpdate {
            status: self.status.take(),
            snapshot: mem::take(&mut self.snapshot),
            interactions: mem::take(&mut self.interactions),
            run: mem::replace(&mut self.run, RunUpdate::None),
            diagnostics: self.diagnostics.drain(..).collect(),
            settled_actions: mem::take(&mut self.settled_actions),
        }
    }
}

struct ActiveInstance {
    id: AppInstanceId,
    last_revision: Option<u64>,
    interaction_revision: Option<u64>,
}

enum OperationOutcome {
    Start(Result<AppInstanceId, RuntimeError>),
    Stop {
        instance: AppInstanceId,
        result: Result<(), RuntimeError>,
    },
}

enum OperationFuture {
    Start(BridgeFuture<Result<AppInstanceId, RuntimeError>>),
    Stop {
        instance: AppInstanceId,
        future: BridgeFuture<Result<(), RuntimeError>>,
    },
}

impl OperationFuture {
    fn poll(&mut self, context: &mut Context<'_>) -> Poll<OperationOutcome> {
        match self {
            Self::Start(future) => future.as_mut().poll(context).map(OperationOutcome::Start),
            Self::Stop { instance, future } => {
                future
                    .as_mut()
                    .poll(context)
                    .map(|result| OperationOutcome::Stop {
                        instance: instance.clone(),
                        result,
                    })
            }
        }
    }
}

struct ActionOperation {
    instance: Option<AppInstanceId>,
    token: UiActionToken,
    future: BridgeFuture<Result<(), RuntimeError>>,
}

struct RunDelta {
    state: Option<RunState>,
    entries: Vec<RunEventEntry>,
    lagged_add: u64,
    closed: bool,
    receipt: Option<RunSteerReceipt>,
}

struct ActiveRun {
    instance: AppInstanceId,
    run_id: RunId,
    state: RunState,
    next_sequence: Option<RunEventSequence>,
    events_closed: bool,
    completion: Option<BridgeFuture<Result<(), RuntimeError>>>,
    event_wait: Option<BridgeFuture<Result<RunEventStreamOutcome, RuntimeError>>>,
}

pub(super) fn spawn_worker<S: BridgeUiState>(
    app: AppHandle<S>,
    driver: Arc<dyn BridgeDriver>,
    command_rx: Receiver<BridgeCommand>,
    actions: UiActionQueue,
    wake: Arc<WakeState>,
) -> Result<JoinHandle<()>, BridgeStartError> {
    thread::Builder::new()
        .name("freya-rune-bridge".to_owned())
        .spawn(move || {
            BridgeWorker::new(app, driver, command_rx, actions, wake).run();
        })
        .map_err(|error| {
            BridgeStartError::new(format!(
                "failed to spawn the runtime bridge command thread: {error}"
            ))
        })
}

struct BridgeWorker<S: BridgeUiState> {
    app: AppHandle<S>,
    driver: Arc<dyn BridgeDriver>,
    command_rx: Receiver<BridgeCommand>,
    actions: UiActionQueue,
    wake: Arc<WakeState>,
    outbox: Arc<Mutex<BridgeOutbox>>,
    active: Option<ActiveInstance>,
    wait_future: Option<BridgeFuture<Result<UiSnapshot, RuntimeError>>>,
    interaction_wait: Option<BridgeFuture<Result<PendingInteractionSnapshot, RuntimeError>>>,
    operation: Option<OperationFuture>,
    action: Option<ActionOperation>,
    run: Option<ActiveRun>,
}

impl<S: BridgeUiState> BridgeWorker<S> {
    fn new(
        app: AppHandle<S>,
        driver: Arc<dyn BridgeDriver>,
        command_rx: Receiver<BridgeCommand>,
        actions: UiActionQueue,
        wake: Arc<WakeState>,
    ) -> Self {
        Self {
            app,
            driver,
            command_rx,
            actions,
            wake,
            outbox: Arc::new(Mutex::new(BridgeOutbox::default())),
            active: None,
            wait_future: None,
            interaction_wait: None,
            operation: None,
            action: None,
            run: None,
        }
    }

    fn run(mut self) {
        self.wake.set_current_thread();
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        loop {
            if self.wake.is_shutdown() {
                break;
            }
            let mut progressed = false;

            if let Some(operation) = self.operation.as_mut() {
                let mut context = Context::from_waker(&waker);
                if let Poll::Ready(outcome) = operation.poll(&mut context) {
                    self.operation = None;
                    self.finish_operation(outcome);
                    progressed = true;
                }
            }

            let action_outcome = match self.action.as_mut() {
                Some(action) => {
                    let mut context = Context::from_waker(&waker);
                    Some(action.future.as_mut().poll(&mut context))
                }
                None => None,
            };
            if let Some(Poll::Ready(result)) = action_outcome {
                if let Some(action) = self.action.take() {
                    self.finish_action(action.instance, action.token, result);
                    progressed = true;
                }
            }

            if self.operation.is_none() {
                match self.command_rx.try_recv() {
                    Ok(command) => {
                        self.handle_command(command);
                        progressed = true;
                    }
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
                }
            }

            if self.active.is_some() && self.operation.is_none() {
                if self.wait_future.is_none() {
                    if let Some(active) = self.active.as_ref() {
                        let seen_revision = active.last_revision.unwrap_or(u64::MAX);
                        self.wait_future = Some(
                            self.driver
                                .wait_ui_snapshot(active.id.clone(), seen_revision),
                        );
                    }
                }
                if self.interaction_wait.is_none() {
                    if let Some(active) = self.active.as_ref() {
                        let seen_revision = active.interaction_revision.unwrap_or(u64::MAX);
                        self.interaction_wait =
                            Some(self.driver.wait_pending_interaction_snapshot(
                                active.id.clone(),
                                seen_revision,
                            ));
                    }
                }
            }

            if self
                .run
                .as_ref()
                .is_some_and(|run| run.event_wait.is_none() && !run.events_closed)
            {
                let next_wait = self.run.as_ref().and_then(|run| {
                    run.next_sequence
                        .map(|sequence| (run.run_id.clone(), sequence))
                });
                if let Some((run_id, sequence)) = next_wait {
                    let future = self.driver.wait_run_event(run_id, sequence);
                    if let Some(run) = self.run.as_mut() {
                        run.event_wait = Some(future);
                    }
                }
            }

            if let Some(wait_future) = self.wait_future.as_mut() {
                let mut context = Context::from_waker(&waker);
                if let Poll::Ready(result) = wait_future.as_mut().poll(&mut context) {
                    self.wait_future = None;
                    self.finish_snapshot_wait(result);
                    progressed = true;
                }
            }

            if let Some(interaction_wait) = self.interaction_wait.as_mut() {
                let mut context = Context::from_waker(&waker);
                if let Poll::Ready(result) = interaction_wait.as_mut().poll(&mut context) {
                    self.interaction_wait = None;
                    self.finish_interaction_wait(result);
                    progressed = true;
                }
            }

            let event_outcome = match self.run.as_mut().and_then(|run| run.event_wait.as_mut()) {
                Some(future) => {
                    let mut context = Context::from_waker(&waker);
                    Some(future.as_mut().poll(&mut context))
                }
                None => None,
            };
            if let Some(Poll::Ready(result)) = event_outcome {
                if let Some(run) = self.run.as_mut() {
                    run.event_wait = None;
                }
                self.finish_run_event_wait(result);
                progressed = true;
            }

            let completion_outcome = match self.run.as_mut().and_then(|run| run.completion.as_mut())
            {
                Some(future) => {
                    let mut context = Context::from_waker(&waker);
                    Some(future.as_mut().poll(&mut context))
                }
                None => None,
            };
            if let Some(Poll::Ready(result)) = completion_outcome {
                if let Some(run) = self.run.as_mut() {
                    run.completion = None;
                }
                self.finish_run_completion(result);
                progressed = true;
            }

            self.prune_finished_run();

            if self.operation.is_none() && self.action.is_none() {
                if let Some(request) = self.actions.try_take_current() {
                    self.start_action(request);
                    progressed = true;
                }
            }

            if progressed {
                continue;
            }
            thread::park();
        }
        self.operation = None;
        self.action = None;
        self.wait_future = None;
        self.interaction_wait = None;
        self.run = None;
        self.active = None;
        self.actions.set_scope(ActionScope::idle());
        self.actions.clear();
        self.publish(|outbox| outbox.set_idle());
    }

    fn publish(&self, mutate: impl FnOnce(&mut BridgeOutbox)) {
        let should_schedule = {
            let mut outbox = lock(&self.outbox);
            mutate(&mut outbox);
            if outbox.scheduled {
                false
            } else {
                outbox.scheduled = true;
                true
            }
        };
        if !should_schedule {
            return;
        }
        let outbox = Arc::clone(&self.outbox);
        let actions = self.actions.clone();
        let app = self.app.clone();
        app.update_if(move |state, tx| {
            let update = {
                let mut outbox = lock(&outbox);
                outbox.drain()
            };
            let presentation = state.bridge_presentation_mut();
            let previous_scope = presentation.action_scope();
            let changed = presentation.apply(update, tx);
            if !presentation.is_running() || presentation.snapshot().is_none() {
                actions.clear_scope_if(&previous_scope);
            }
            changed
        });
    }

    fn handle_command(&mut self, command: BridgeCommand) {
        match command {
            BridgeCommand::Start { app, plugins } => {
                if self.active.is_some() {
                    let app_id = app.id().as_str().to_owned();
                    self.publish(|outbox| {
                        outbox.push_diagnostic(BridgeDiagnostic::start_rejected(&app_id));
                    });
                    return;
                }
                self.wait_future = None;
                self.interaction_wait = None;
                self.run = None;
                self.publish(|outbox| outbox.set_starting());
                let future = self.driver.start_app(app, plugins);
                self.operation = Some(OperationFuture::Start(future));
            }
            BridgeCommand::Stop => {
                self.run = None;
                let Some(active) = self.active.take() else {
                    return;
                };
                self.wait_future = None;
                self.interaction_wait = None;
                self.actions.set_scope(ActionScope::idle());
                let instance = active.id;
                self.publish(|outbox| outbox.set_stopping(instance.clone()));
                let future = self.driver.stop_app(instance.clone());
                self.operation = Some(OperationFuture::Stop { instance, future });
            }
            BridgeCommand::ResolveInteraction {
                instance,
                token,
                decision,
            } => self.resolve_interaction(instance, token, decision),
            BridgeCommand::StartRun {
                instance,
                command,
                input,
            } => self.start_run(instance, command, input),
            BridgeCommand::SteerRun {
                instance,
                run,
                input,
            } => self.steer_run(instance, run, input),
            BridgeCommand::CancelRun { instance, run } => self.cancel_run(instance, run),
        }
    }

    fn start_run(&mut self, instance: AppInstanceId, command: String, input: HostValue) {
        let Some(active_id) = self.active.as_ref().map(|active| active.id.clone()) else {
            return;
        };
        if active_id != instance {
            return;
        }
        if self
            .run
            .as_ref()
            .is_some_and(|run| !run.state.is_terminal())
        {
            self.publish(|outbox| {
                outbox.push_diagnostic(BridgeDiagnostic::run_rejected(
                    Some(instance),
                    "a run is already active on this app instance",
                ));
            });
            return;
        }
        if !validate_run_command(&command) {
            self.publish(|outbox| {
                outbox.clear_run();
                outbox.push_diagnostic(BridgeDiagnostic::run_rejected(
                    Some(instance),
                    format!(
                        "the run command must be 1 to {} UTF-8 bytes",
                        crate::run::MAX_RUN_COMMAND_NAME_BYTES
                    ),
                ));
            });
            return;
        }
        if !validate_run_input(&input) {
            self.publish(|outbox| {
                outbox.clear_run();
                outbox.push_diagnostic(BridgeDiagnostic::run_rejected(
                    Some(instance),
                    "the run input exceeds the bounded host run input limits",
                ));
            });
            return;
        }
        self.run = None;
        match self.driver.start_run(&instance, command, input) {
            Ok(started) => {
                let (run_id, completion) = started.into_parts();
                self.run = Some(ActiveRun {
                    instance: instance.clone(),
                    run_id: run_id.clone(),
                    state: RunState::Running,
                    next_sequence: Some(RunEventSequence::FIRST),
                    events_closed: false,
                    completion: Some(completion),
                    event_wait: None,
                });
                self.publish(|outbox| outbox.start_run(instance, run_id));
            }
            Err(error) => {
                if is_instance_gone(&error) {
                    self.active = None;
                    self.wait_future = None;
                    self.interaction_wait = None;
                    self.actions.set_scope(ActionScope::idle());
                    self.publish(|outbox| {
                        outbox.set_idle();
                        outbox.push_diagnostic(BridgeDiagnostic::run_start_failed(
                            Some(instance),
                            &error,
                        ));
                    });
                } else {
                    self.publish(|outbox| {
                        outbox.clear_run();
                        outbox.push_diagnostic(BridgeDiagnostic::run_start_failed(
                            Some(instance),
                            &error,
                        ));
                    });
                }
            }
        }
    }

    fn steer_run(&mut self, instance: AppInstanceId, run: RunId, input: HostValue) {
        let Some(active_id) = self.active.as_ref().map(|active| active.id.clone()) else {
            return;
        };
        if active_id != instance {
            return;
        }
        let Some(active_run) = self.run.as_ref() else {
            return;
        };
        if active_run.instance != instance || active_run.run_id != run {
            return;
        }
        if active_run.state != RunState::Running || active_run.events_closed {
            self.publish(|outbox| {
                outbox.push_diagnostic(BridgeDiagnostic::run_rejected(
                    Some(instance),
                    "the run is not accepting steer input",
                ));
            });
            return;
        }
        if !validate_run_input(&input) {
            self.publish(|outbox| {
                outbox.push_diagnostic(BridgeDiagnostic::run_rejected(
                    Some(instance),
                    "the steer input exceeds the bounded host run input limits",
                ));
            });
            return;
        }
        match self
            .driver
            .steer_run(RunSteerRequest::new(run.clone(), input))
        {
            Ok(receipt) => {
                if receipt.run_id() != &run {
                    self.publish(|outbox| {
                        outbox.push_diagnostic(BridgeDiagnostic::run_rejected(
                            Some(instance),
                            "the steer receipt belongs to another run",
                        ));
                    });
                    return;
                }
                self.publish(|outbox| {
                    outbox.apply_run(
                        instance,
                        run,
                        RunDelta {
                            state: None,
                            entries: Vec::new(),
                            lagged_add: 0,
                            closed: false,
                            receipt: Some(receipt),
                        },
                    );
                });
            }
            Err(error) => {
                self.publish(|outbox| {
                    outbox.push_diagnostic(BridgeDiagnostic::run_steer_failed(
                        Some(instance),
                        &error,
                    ));
                });
            }
        }
    }

    fn cancel_run(&mut self, instance: AppInstanceId, run: RunId) {
        let Some(active_id) = self.active.as_ref().map(|active| active.id.clone()) else {
            return;
        };
        if active_id != instance {
            return;
        }
        let Some(active_run) = self.run.as_ref() else {
            return;
        };
        if active_run.instance != instance || active_run.run_id != run {
            return;
        }
        if active_run.state.is_terminal() || active_run.events_closed {
            return;
        }
        let _was_active = self.driver.cancel_run(&run);
    }

    fn resolve_interaction(
        &mut self,
        instance: AppInstanceId,
        token: InteractionToken,
        decision: ApprovalDecision,
    ) {
        if self.active.as_ref().map(|active| &active.id) != Some(&instance) {
            // A stale UI event from an earlier instance never reaches the
            // runtime; resolving with a foreign token would only be rejected.
            return;
        }
        let response = InteractionResponse::new(token, decision, HostValue::Null);
        match self.driver.resolve_interaction(&instance, response) {
            Ok(_resolution) => {}
            Err(error) => {
                let gone = is_instance_gone(&error);
                if gone {
                    self.active = None;
                    self.run = None;
                    self.interaction_wait = None;
                    self.wait_future = None;
                    self.actions.set_scope(ActionScope::idle());
                    self.publish(|outbox| {
                        outbox.set_idle();
                        outbox.push_diagnostic(BridgeDiagnostic::interaction_failed(
                            Some(instance),
                            &error,
                        ));
                    });
                } else {
                    self.publish(|outbox| {
                        outbox.push_diagnostic(BridgeDiagnostic::interaction_failed(
                            Some(instance),
                            &error,
                        ));
                    });
                }
            }
        }
    }

    fn start_action(&mut self, request: UiActionRequest) {
        let token = request.token();
        let instance = self.active.as_ref().map(|active| active.id.clone());
        let future = self.driver.dispatch_ui_action(request);
        self.action = Some(ActionOperation {
            instance,
            token,
            future,
        });
    }

    fn finish_operation(&mut self, outcome: OperationOutcome) {
        match outcome {
            OperationOutcome::Start(result) => self.finish_start(result),
            OperationOutcome::Stop { instance, result } => self.finish_stop(instance, result),
        }
    }

    fn finish_start(&mut self, result: Result<AppInstanceId, RuntimeError>) {
        let instance = match result {
            Ok(instance) => instance,
            Err(error) => {
                self.active = None;
                self.run = None;
                self.publish(|outbox| {
                    outbox.set_idle();
                    outbox.push_diagnostic(BridgeDiagnostic::start_failed(&error));
                });
                return;
            }
        };

        let mut diagnostics = Vec::new();
        let mut last_revision = None;
        let snapshot = match self.driver.ui_snapshot(&instance) {
            Ok(snapshot) if snapshot.instance_id() == &instance => {
                last_revision = Some(snapshot.revision());
                Some(snapshot)
            }
            Ok(_) => {
                diagnostics.push(BridgeDiagnostic::snapshot_failed(
                    instance.clone(),
                    None,
                    "the initial snapshot belongs to another app instance",
                ));
                None
            }
            Err(error) => {
                if is_instance_gone(&error) {
                    self.active = None;
                    self.run = None;
                    self.interaction_wait = None;
                    self.publish(|outbox| {
                        outbox.set_idle();
                        outbox.push_diagnostic(BridgeDiagnostic::snapshot_failed(
                            instance,
                            Some(error.code()),
                            error.message(),
                        ));
                    });
                    return;
                }
                diagnostics.push(BridgeDiagnostic::snapshot_failed(
                    instance.clone(),
                    Some(error.code()),
                    error.message(),
                ));
                None
            }
        };
        let mut interaction_revision = None;
        let pending = match self.driver.pending_interaction_snapshot(&instance) {
            Ok(pending) if pending.instance_id() == &instance => {
                interaction_revision = Some(pending.revision());
                Some(pending)
            }
            Ok(_) => {
                diagnostics.push(BridgeDiagnostic::interaction_failed(
                    Some(instance.clone()),
                    &RuntimeError::new(
                        RuntimeErrorCode::InteractionRejected,
                        "the initial pending interactions belong to another app instance",
                    ),
                ));
                None
            }
            Err(error) => {
                if is_instance_gone(&error) {
                    self.active = None;
                    self.run = None;
                    self.interaction_wait = None;
                    self.publish(|outbox| {
                        outbox.set_idle();
                        outbox.push_diagnostic(BridgeDiagnostic::interaction_failed(
                            Some(instance),
                            &error,
                        ));
                    });
                    return;
                }
                diagnostics.push(BridgeDiagnostic::interaction_failed(
                    Some(instance.clone()),
                    &error,
                ));
                None
            }
        };
        self.active = Some(ActiveInstance {
            id: instance.clone(),
            last_revision,
            interaction_revision,
        });
        self.actions.set_scope(ActionScope::running(
            &instance,
            snapshot.as_ref().map(UiSnapshot::revision),
        ));
        self.publish(|outbox| {
            outbox.set_running(instance, snapshot);
            if let Some(pending) = pending {
                outbox.set_interactions(pending);
            }
            for diagnostic in diagnostics {
                outbox.push_diagnostic(diagnostic);
            }
        });
    }

    fn finish_stop(&mut self, instance: AppInstanceId, result: Result<(), RuntimeError>) {
        match result {
            Ok(()) => self.publish(|outbox| outbox.set_idle()),
            Err(error) => self.publish(|outbox| {
                outbox.set_idle();
                outbox.push_diagnostic(BridgeDiagnostic::stop_failed(instance, &error));
            }),
        }
    }

    fn finish_action(
        &mut self,
        instance: Option<AppInstanceId>,
        token: UiActionToken,
        result: Result<(), RuntimeError>,
    ) {
        let active_id = self.active.as_ref().map(|active| active.id.clone());
        match (&instance, &active_id) {
            (Some(action_instance), Some(current)) if action_instance == current => {}
            (None, None) => {
                // No instance was active when this action was dispatched; its
                // rejection diagnostic still belongs on the UI without
                // touching any instance state.
                match result {
                    Err(error) => self.publish(|outbox| {
                        outbox.push_diagnostic(BridgeDiagnostic::action_failed(None, &error));
                        outbox.push_settled_action(token, false);
                    }),
                    Ok(()) => self.publish(|outbox| outbox.push_settled_action(token, true)),
                }
                return;
            }
            _ => {
                // The instance was stopped or replaced while this action was in
                // flight; its outcome is fenced and must not touch the new state.
                return;
            }
        }
        let active_id = match active_id {
            Some(active) => active,
            None => return,
        };
        match result {
            Err(error) => {
                let gone = is_instance_gone(&error);
                if gone {
                    self.active = None;
                    self.run = None;
                    self.interaction_wait = None;
                    self.wait_future = None;
                    self.actions.set_scope(ActionScope::idle());
                    self.publish(|outbox| {
                        outbox.set_idle();
                        outbox.push_diagnostic(BridgeDiagnostic::action_failed(instance, &error));
                        outbox.push_settled_action(token, false);
                    });
                } else {
                    self.publish(|outbox| {
                        outbox.push_diagnostic(BridgeDiagnostic::action_failed(instance, &error));
                        outbox.push_settled_action(token, false);
                    });
                }
            }
            Ok(()) => {
                let previous_revision = self.active.as_ref().and_then(|a| a.last_revision);
                let snapshot = match self.driver.ui_snapshot(&active_id) {
                    Ok(snapshot) if snapshot.instance_id() == &active_id => Some(snapshot),
                    Ok(_) => {
                        self.publish(|outbox| {
                            outbox.push_diagnostic(BridgeDiagnostic::snapshot_failed(
                                active_id.clone(),
                                None,
                                "the post-action snapshot belongs to another app instance",
                            ));
                            outbox.push_settled_action(token, false);
                        });
                        return;
                    }
                    Err(error) if is_instance_gone(&error) => {
                        self.active = None;
                        self.run = None;
                        self.interaction_wait = None;
                        self.wait_future = None;
                        self.actions.set_scope(ActionScope::idle());
                        self.publish(|outbox| {
                            outbox.set_idle();
                            outbox
                                .push_diagnostic(BridgeDiagnostic::action_failed(instance, &error));
                            outbox.push_settled_action(token, false);
                        });
                        return;
                    }
                    Err(error) => {
                        self.publish(|outbox| {
                            outbox.push_diagnostic(BridgeDiagnostic::snapshot_failed(
                                active_id.clone(),
                                Some(error.code()),
                                error.message(),
                            ));
                            outbox.push_settled_action(token, false);
                        });
                        return;
                    }
                };
                let snapshot = match snapshot {
                    Some(snapshot) => snapshot,
                    None => return,
                };
                let advanced =
                    previous_revision.is_none_or(|revision| snapshot.revision() > revision);
                if !advanced {
                    let render_failed = match self.driver.ui_render_failures(&active_id) {
                        Ok(failures) => failures.into_iter().next(),
                        Err(error) if is_instance_gone(&error) => {
                            self.active = None;
                            self.run = None;
                            self.interaction_wait = None;
                            self.wait_future = None;
                            self.actions.set_scope(ActionScope::idle());
                            self.publish(|outbox| {
                                outbox.set_idle();
                                outbox.push_diagnostic(BridgeDiagnostic::action_failed(
                                    instance, &error,
                                ));
                                outbox.push_settled_action(token, false);
                            });
                            return;
                        }
                        Err(_) => None,
                    };
                    if let Some(failure) = render_failed {
                        self.publish(|outbox| {
                            outbox.push_diagnostic(BridgeDiagnostic::action_render_failed(
                                Some(active_id.clone()),
                                &failure,
                            ));
                            outbox.push_settled_action(token, false);
                        });
                    } else {
                        self.publish(|outbox| outbox.push_settled_action(token, true));
                    }
                    return;
                }
                if let Some(active) = self.active.as_mut() {
                    active.last_revision = Some(snapshot.revision());
                }
                self.actions
                    .set_scope(ActionScope::running(&active_id, Some(snapshot.revision())));
                self.publish(|outbox| {
                    outbox.set_snapshot(snapshot);
                    outbox.push_settled_action(token, true);
                });
            }
        }
    }

    fn finish_run_event_wait(&mut self, result: Result<RunEventStreamOutcome, RuntimeError>) {
        let Some((instance, run_id)) = self
            .run
            .as_ref()
            .map(|run| (run.instance.clone(), run.run_id.clone()))
        else {
            return;
        };
        match result {
            Ok(RunEventStreamOutcome::Event(event)) => {
                if event.instance_id() != &instance || event.run_id() != &run_id {
                    return;
                }
                let Some(expected) = self.run.as_ref().and_then(|run| run.next_sequence) else {
                    return;
                };
                if event.sequence() < expected {
                    return;
                }
                let gap = event.sequence().get().saturating_sub(expected.get());
                let entry = RunEventEntry::from_event(&event);
                let next_state = match event.kind() {
                    RunEventKind::State(state) => Some(*state),
                    RunEventKind::StreamChunk(_) | RunEventKind::ToolProgress(_) => None,
                };
                let next_sequence = event.sequence().next();
                if let Some(run) = self.run.as_mut() {
                    if let Some(state) = next_state {
                        run.state = state;
                    }
                    run.next_sequence = next_sequence;
                    if next_sequence.is_none() {
                        run.events_closed = true;
                    }
                }
                let closed = next_sequence.is_none();
                self.publish(|outbox| {
                    outbox.apply_run(
                        instance.clone(),
                        run_id,
                        RunDelta {
                            state: next_state,
                            entries: vec![entry],
                            lagged_add: gap,
                            closed,
                            receipt: None,
                        },
                    );
                    if gap > 0 {
                        outbox.push_diagnostic(BridgeDiagnostic::run_lagged(instance, gap));
                    }
                });
            }
            Ok(RunEventStreamOutcome::Lagged {
                skipped,
                resume_from,
            }) => {
                if let Some(run) = self.run.as_mut() {
                    run.next_sequence = Some(resume_from);
                }
                self.publish(|outbox| {
                    outbox.apply_run(
                        instance.clone(),
                        run_id,
                        RunDelta {
                            state: None,
                            entries: Vec::new(),
                            lagged_add: skipped,
                            closed: false,
                            receipt: None,
                        },
                    );
                    if skipped > 0 {
                        outbox.push_diagnostic(BridgeDiagnostic::run_lagged(instance, skipped));
                    }
                });
            }
            Ok(RunEventStreamOutcome::Closed) => {
                if let Some(run) = self.run.as_mut() {
                    run.events_closed = true;
                    run.next_sequence = None;
                }
                self.publish(|outbox| {
                    outbox.apply_run(
                        instance,
                        run_id,
                        RunDelta {
                            state: None,
                            entries: Vec::new(),
                            lagged_add: 0,
                            closed: true,
                            receipt: None,
                        },
                    );
                });
            }
            Err(error) => {
                if let Some(run) = self.run.as_mut() {
                    run.events_closed = true;
                    run.next_sequence = None;
                }
                self.publish(|outbox| {
                    outbox.apply_run(
                        instance.clone(),
                        run_id,
                        RunDelta {
                            state: None,
                            entries: Vec::new(),
                            lagged_add: 0,
                            closed: true,
                            receipt: None,
                        },
                    );
                    outbox.push_diagnostic(BridgeDiagnostic::run_event_failed(instance, &error));
                });
            }
        }
    }

    fn finish_run_completion(&mut self, result: Result<(), RuntimeError>) {
        let Some((instance, run_id)) = self
            .run
            .as_ref()
            .map(|run| (run.instance.clone(), run.run_id.clone()))
        else {
            return;
        };
        let (state, diagnostic) = match result {
            Ok(()) => (RunState::Completed, None),
            Err(error) if error.code() == RuntimeErrorCode::RunCancelled => {
                (RunState::Cancelled, None)
            }
            Err(error) => (
                RunState::Failed,
                Some(BridgeDiagnostic::run_failed(instance.clone(), &error)),
            ),
        };
        if let Some(run) = self.run.as_mut() {
            run.state = state;
        }
        self.publish(|outbox| {
            outbox.apply_run(
                instance,
                run_id,
                RunDelta {
                    state: Some(state),
                    entries: Vec::new(),
                    lagged_add: 0,
                    closed: false,
                    receipt: None,
                },
            );
            if let Some(diagnostic) = diagnostic {
                outbox.push_diagnostic(diagnostic);
            }
        });
    }

    fn prune_finished_run(&mut self) {
        if self
            .run
            .as_ref()
            .is_some_and(|run| run.events_closed && run.completion.is_none())
        {
            self.run = None;
        }
    }

    fn finish_snapshot_wait(&mut self, result: Result<UiSnapshot, RuntimeError>) {
        let Some(active_id) = self.active.as_ref().map(|active| active.id.clone()) else {
            return;
        };
        match result {
            Ok(snapshot) => {
                if snapshot.instance_id() != &active_id {
                    return;
                }
                let stale = self
                    .active
                    .as_ref()
                    .and_then(|active| active.last_revision)
                    .is_some_and(|last_revision| snapshot.revision() <= last_revision);
                if stale {
                    return;
                }
                if let Some(active) = self.active.as_mut() {
                    active.last_revision = Some(snapshot.revision());
                }
                self.actions
                    .set_scope(ActionScope::running(&active_id, Some(snapshot.revision())));
                self.publish(|outbox| outbox.set_snapshot(snapshot));
            }
            Err(error) => {
                self.active = None;
                self.run = None;
                self.interaction_wait = None;
                self.actions.set_scope(ActionScope::idle());
                self.publish(|outbox| {
                    outbox.set_idle();
                    outbox.push_diagnostic(BridgeDiagnostic::snapshot_failed(
                        active_id,
                        Some(error.code()),
                        error.message(),
                    ));
                });
            }
        }
    }

    fn finish_interaction_wait(
        &mut self,
        result: Result<PendingInteractionSnapshot, RuntimeError>,
    ) {
        let Some(active_id) = self.active.as_ref().map(|active| active.id.clone()) else {
            return;
        };
        match result {
            Ok(snapshot) => {
                if snapshot.instance_id() != &active_id {
                    return;
                }
                let stale = self
                    .active
                    .as_ref()
                    .and_then(|active| active.interaction_revision)
                    .is_some_and(|last_revision| snapshot.revision() < last_revision);
                if stale {
                    return;
                }
                if let Some(active) = self.active.as_mut() {
                    active.interaction_revision = Some(snapshot.revision());
                }
                self.publish(|outbox| outbox.set_interactions(snapshot));
            }
            Err(error) => {
                self.active = None;
                self.run = None;
                self.wait_future = None;
                self.actions.set_scope(ActionScope::idle());
                self.publish(|outbox| {
                    outbox.set_idle();
                    outbox.push_diagnostic(BridgeDiagnostic::interaction_failed(
                        Some(active_id),
                        &error,
                    ));
                });
            }
        }
    }
}

fn push_bounded_view(events: &mut Vec<RunEventView>, view: RunEventView) {
    if events.len() == MAX_RUN_PRESENTED_EVENTS {
        let _dropped = events.remove(0);
    }
    events.push(view);
}

fn is_instance_gone(error: &RuntimeError) -> bool {
    matches!(
        error.code(),
        RuntimeErrorCode::InstanceStopped | RuntimeErrorCode::InstanceNotFound
    )
}
