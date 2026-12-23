//! Background runtime bridge for the Rune desktop adapter.
//!
//! The Rune UI thread never awaits a runtime future, calls Lua, or blocks on a
//! runtime lock or command. One dedicated `std::thread` drives every async
//! [`RuntimeHandle`] operation through a small thread-waker executor; no second
//! Tokio runtime is created. Commands and UI action requests enter through two
//! bounded channels, and enqueueing fails fast with [`BridgeSubmitError`] when
//! a queue is full or closed instead of blocking the UI thread.
//!
//! # Snapshot wake and coalescing
//!
//! The command thread watches the active instance with
//! `RuntimeHandle::wait_ui_snapshot`, ignores snapshots whose revision is not
//! newer than the last accepted revision, and publishes the newest owned
//! [`UiSnapshot`] through Rune's thread-safe [`AppHandle::update_if`]. Multiple
//! snapshots published before the UI drains updates coalesce in a small
//! latest-wins outbox, so one UI update applies only the newest snapshot. Stop,
//! start failure, instance failure and shutdown clear the cached snapshot and
//! notify the UI. The outbox lock is held only to copy owned data; it is never
//! held across an `await` or a runtime call.
//!
//! The UI-thread cache is [`BridgePresentation`]: presentation-only data with
//! the lifecycle [`BridgeStatus`], the latest owned [`UiSnapshot`] (or `None`),
//! bounded diagnostics and the [`PresentationState`] reconciled from each
//! accepted snapshot. It holds no plugin context, Lua state, capability object,
//! Rune element or window handle. A Rune app state implements [`BridgeUiState`]
//! to expose that cache; the trusted shell keeps its windows, theme and slot
//! composition beside it. View functions map the cached snapshot with
//! `map_snapshot_with_state`/`map_view_with_state` (or the stateless
//! `map_snapshot`/`map_view`) on the UI thread and never call the runtime or
//! Lua.
//!
//! # Actions and lifecycle
//!
//! [`UiActionQueue`] is the bounded `UiActionRequest` queue usable as the
//! presentation layer's [`UiActionSink`]. UI events enqueue non-blockingly;
//! the command thread drains accepted requests in order and runs at most one
//! `RuntimeHandle::dispatch_ui_action` at a time, so no action executes twice
//! and FIFO order is preserved. While that action future is in flight the same
//! thread keeps servicing lifecycle commands, snapshot and interaction watch
//! futures, run event/completion waits and interaction resolutions, so a slow
//! action (for example a synchronous Chat turn) cannot starve Stop, StartRun,
//! SteerRun, CancelRun or ResolveInteraction. Queued actions wait until the
//! in-flight action settles. A rejected, stale or failed action becomes a
//! bounded [`BridgeDiagnostic`] in [`BridgePresentation`] and never panics.
//! When `dispatch_ui_action` returns `Ok(())` the worker reads the committed
//! snapshot and, if its revision did not advance, checks
//! [`BridgeDriver::ui_render_failures`]; a clean unchanged-revision settlement
//! releases the pending control guard on settlement, while a failed follow-up
//! render also publishes a bounded `ActionFailed` diagnostic instead of
//! stranding the control, and the last committed tree stays valid for retry. A successful action re-renders in the runtime, advances
//! the snapshot revision and wakes the watcher, so older tokens are stale;
//! its settled token also reconciles a submitted button/input draft against
//! the committed snapshot on the UI thread.
//!
//! Every queued action is stamped with the snapshot instance and revision that
//! was current when it was submitted. When a newer snapshot is accepted, a
//! contribution disappears, the instance stops or the queue is cleared, queued
//! requests that no longer match that scope are discarded instead of being
//! dispatched; runtime token authorization still rejects any in-flight request
//! whose token became stale or revoked. Late UI events from removed trees can
//! therefore never execute after an unload or stop.
//!
//! # Unload placeholders and local state cleanup
//!
//! When a previously rendered contribution disappears from a newer snapshot,
//! [`BridgePresentation`] retains one host-owned
//! [`ContributionPlaceholder`] for its slot and contribution id, without any
//! stale tree, title, label, node key or action handler. Reloading that
//! contribution id clears the placeholder, and an empty snapshot, stop, start
//! failure or instance failure clears every placeholder so the host slot
//! placeholder state returns. Reconciliation on the UI thread also drops local
//! [`PresentationState`] editors, drafts, selections, IME composition, focus,
//! checkbox and select guards belonging to vanished nodes or contributions, and
//! blurs a removed focused editor.
//!
//! [`RuntimeBridge::start_app`] submits a start command with the app and
//! private plugin packages; success selects that instance and starts watching
//! its snapshots. [`RuntimeBridge::stop_app`] stops the current instance,
//! cancels its snapshot watcher before the runtime call, clears the cached
//! snapshot and returns to idle. Start while an instance is active is rejected
//! with a diagnostic; submit stop and then start to replace an instance.
//!
//! # Runs
//!
//! [`RuntimeBridge::start_run`], [`RuntimeBridge::steer_run`] and
//! [`RuntimeBridge::cancel_run`] submit bounded non-blocking commands carrying
//! the active instance and run identities. The command thread fences stale or
//! foreign targets, validates host command and input bounds, forwards
//! [`BridgeDriver::start_run`], [`BridgeDriver::steer_run`] and
//! [`BridgeDriver::cancel_run`], owns the started run's completion future and
//! polls it together with cursor-based [`BridgeDriver::wait_run_event`] waits on
//! the same thread-waker loop. Owned [`RunPresentation`] updates are coalesced
//! in the outbox and applied on the Rune UI thread inside
//! [`BridgePresentation`]: at most [`crate::MAX_RUN_PRESENTED_EVENTS`] ordered
//! transient event views, bounded accumulated stream text, a lag counter, the
//! closed flag and the last steer receipt. Stop, instance failure or
//! replacement, a new run replacing a terminal one, and shutdown clear the run
//! presentation and drop in-flight run futures (cancelling the run). Start,
//! steer, event, completion and lag failures become bounded diagnostics. Run
//! command and steer drafts stay in the host editors until an accepted run
//! start or steer receipt settles them; rejection diagnostics keep the typed
//! draft, and an accepted settlement removes only the submitted prefix so new
//! typing after submission is preserved. Pending interaction resolutions are
//! guarded per token on the UI thread until the pending snapshot advances or
//! an interaction diagnostic arrives, so rapid clicks enqueue one command.
//!
//! # Shutdown
//!
//! [`RuntimeBridge::shutdown`] (and dropping the bridge) signals the command
//! thread, wakes it from any pending driver wait with the thread waker, drops
//! any in-flight operation future, publishes an idle/cleared presentation
//! update and joins the thread. It never waits for pending runtime work to
//! finish, so a blocked runtime operation cannot deadlock the UI thread.
//! Dropping a pending real `start_app` future runs the runtime's start cleanup
//! guard; callers that need graceful teardown should submit a stop and wait
//! for the idle status before shutting the bridge down.
//!
//! [`AppHandle::update_if`]: rune::AppHandle::update_if

#[cfg(test)]
mod tests;
mod worker;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use freya_runtime::{
    AppInstanceId, HostValue, InteractionResolution, InteractionResponse, InteractionToken,
    LuaPackage, PendingInteraction, PendingInteractionSnapshot, RunEventSequence,
    RunEventStreamOutcome, RunId, RunState, RunSteerReceipt, RunSteerRequest, RuntimeError,
    RuntimeErrorCode, RuntimeHandle, UiActionRequest, UiActionToken, UiContributionId,
    UiProtocolVersion, UiRenderFailure, UiSlot, UiSnapshot,
};
use rune::{AppHandle, TextEdit, Tx};

use crate::presentation::{PresentationState, UiActionSink};
use crate::run::{RunEventView, RunPresentation};
use worker::{BridgeCommand, WakeState};

const DEFAULT_COMMAND_CAPACITY: usize = 16;
const DEFAULT_ACTION_CAPACITY: usize = 64;

/// Oldest diagnostics are discarded once this many are retained.
pub(super) const MAX_BRIDGE_DIAGNOSTICS: usize = 32;

/// Oldest contribution placeholders are discarded once this many are retained.
const MAX_RETAINED_PLACEHOLDERS: usize = 64;

/// Maximum pending interaction requests presented by the UI at once.
///
/// The runtime pending table already bounds requests per instance; this extra
/// presentation bound keeps a frontend snapshot small even when a host
/// configures a larger runtime capacity. The oldest pending requests are
/// presented first so resolving one advances to the next pending request.
pub(super) const MAX_PRESENTED_INTERACTIONS: usize = 32;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Host-owned placeholder for a contribution that disappeared from a newer
/// snapshot.
///
/// The placeholder records only the removed contribution id, its former
/// authorized slot and the position hint it occupied inside that slot. It
/// intentionally carries no semantic tree, title, accessibility label, Rune
/// key or action handler from the removed view: the trusted shell renders a
/// generic host placeholder keyed in the `freya-shell:` namespace instead.
/// Reloading the same contribution id removes the placeholder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContributionPlaceholder {
    contribution_id: UiContributionId,
    slot: UiSlot,
    slot_index: usize,
}

impl ContributionPlaceholder {
    fn new(contribution_id: UiContributionId, slot: UiSlot, slot_index: usize) -> Self {
        Self {
            contribution_id,
            slot,
            slot_index,
        }
    }

    /// Returns the contribution id whose view is no longer present.
    pub fn contribution_id(&self) -> &UiContributionId {
        &self.contribution_id
    }

    /// Returns the slot the removed contribution was rendered in.
    pub const fn slot(&self) -> UiSlot {
        self.slot
    }

    /// Returns the zero-based position the removed contribution occupied inside
    /// its slot when it was retired.
    ///
    /// The shell uses this deterministic hint to keep its placeholder near the
    /// removed view's former layout position without reordering live views.
    pub const fn slot_index(&self) -> usize {
        self.slot_index
    }
}

/// Snapshot scope used to fence queued UI action requests.
///
/// A request is stamped with the scope current at submission; the background
/// command thread discards it when the scope it was submitted under is no
/// longer current. A scope without an active snapshot is valid so direct
/// lifecycle tests may still queue commands while starting or stopping.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ActionScope {
    instance: Option<AppInstanceId>,
    revision: Option<u64>,
}

impl ActionScope {
    pub(crate) fn idle() -> Self {
        Self::default()
    }

    pub(crate) fn running(instance: &AppInstanceId, revision: Option<u64>) -> Self {
        Self {
            instance: Some(instance.clone()),
            revision,
        }
    }
}

/// A boxed future returned by one [`BridgeDriver`] runtime operation.
///
/// The future owns its clones of any runtime handle, so the bridge thread can
/// keep it across command-loop iterations without borrowing the handle.
pub type BridgeFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// The async runtime surface driven by the bridge command thread.
///
/// [`RuntimeHandle`] implements this trait by cloning the lightweight handle
/// into each boxed future. The trait is a seam for deterministic adapter tests:
/// a test driver can gate futures, observe call order and inject stale
/// snapshots or runtime errors without constructing a model provider. The
/// bridge calls these methods only from its background command thread and
/// polls each future without blocking; implementations must not block inside
/// a future's `poll`.
pub trait BridgeDriver: Send + Sync + 'static {
    /// Starts one app and its private plugin packages and returns the instance id.
    fn start_app(
        &self,
        app: LuaPackage,
        plugins: Vec<LuaPackage>,
    ) -> BridgeFuture<Result<AppInstanceId, RuntimeError>>;

    /// Stops one app instance.
    fn stop_app(&self, instance: AppInstanceId) -> BridgeFuture<Result<(), RuntimeError>>;

    /// Copies the current owned snapshot of one instance.
    ///
    /// # Errors
    ///
    /// Returns the runtime error for a missing or stopped instance.
    fn ui_snapshot(&self, instance: &AppInstanceId) -> Result<UiSnapshot, RuntimeError>;

    /// Waits for a snapshot whose revision differs from `seen_revision`.
    fn wait_ui_snapshot(
        &self,
        instance: AppInstanceId,
        seen_revision: u64,
    ) -> BridgeFuture<Result<UiSnapshot, RuntimeError>>;

    /// Dispatches one action request after runtime token authorization.
    fn dispatch_ui_action(
        &self,
        request: UiActionRequest,
    ) -> BridgeFuture<Result<(), RuntimeError>>;

    /// Returns the view render-failure diagnostics recorded for `instance`.
    ///
    /// A successful action dispatch returns `Ok(())` even when its follow-up
    /// view render failed and left the committed snapshot revision unchanged.
    /// The bridge checks this after an action when the snapshot revision did
    /// not advance so it can publish a bounded diagnostic for a failed render
    /// while clean settlements still release pending control guards. Test
    /// drivers that do not model render scheduling keep the default empty
    /// result.
    fn ui_render_failures(
        &self,
        _instance: &AppInstanceId,
    ) -> Result<Vec<UiRenderFailure>, RuntimeError> {
        Ok(Vec::new())
    }

    /// Copies the current revisioned pending interaction snapshot of one
    /// instance.
    ///
    /// # Errors
    ///
    /// Returns the runtime error for a missing or stopped instance.
    fn pending_interaction_snapshot(
        &self,
        instance: &AppInstanceId,
    ) -> Result<PendingInteractionSnapshot, RuntimeError>;

    /// Waits for a pending interaction snapshot whose revision differs from
    /// `seen_revision`.
    fn wait_pending_interaction_snapshot(
        &self,
        instance: AppInstanceId,
        seen_revision: u64,
    ) -> BridgeFuture<Result<PendingInteractionSnapshot, RuntimeError>>;

    /// Answers one pending interaction request with the opaque token taken from
    /// a delivered pending view.
    ///
    /// The call runs on the background command thread, never the UI thread. It
    /// must not block on Lua or await: runtime validation rejects unknown,
    /// forged, foreign, stale, revoked and already-answered tokens before any
    /// waiter observes a decision.
    fn resolve_interaction(
        &self,
        instance: &AppInstanceId,
        response: InteractionResponse,
    ) -> Result<InteractionResolution, RuntimeError>;

    /// Starts one Lua app command as a cancellable run on `instance`.
    ///
    /// The returned [`BridgeStartedRun`] owns the run identity and the
    /// completion future the command thread polls; dropping that future
    /// cancels the run through the runtime handle. Implementations must not
    /// block inside the call or the completion future's `poll`.
    ///
    /// # Errors
    ///
    /// Returns the runtime error from `RuntimeHandle::start_run`.
    fn start_run(
        &self,
        instance: &AppInstanceId,
        command: String,
        input: HostValue,
    ) -> Result<BridgeStartedRun, RuntimeError>;

    /// Queues one cooperative steer input for one run.
    ///
    /// This is a non-blocking seam called only from the background command
    /// thread. The runtime validates run ownership, lifecycle state, input
    /// bounds and queue capacity and returns a receipt or a structured error.
    ///
    /// # Errors
    ///
    /// Returns the runtime error from `RuntimeHandle::steer_run`.
    fn steer_run(&self, request: RunSteerRequest) -> Result<RunSteerReceipt, RuntimeError>;

    /// Cancels one active run and returns whether it was still active.
    fn cancel_run(&self, run: &RunId) -> bool;

    /// Waits for the next transient run event, explicit lag notice or close
    /// at or after `since` on one run's bounded stream.
    fn wait_run_event(
        &self,
        run: RunId,
        since: RunEventSequence,
    ) -> BridgeFuture<Result<RunEventStreamOutcome, RuntimeError>>;
}

/// A started run returned by [`BridgeDriver::start_run`].
///
/// The value carries the runtime-assigned run identity and the boxed completion
/// future the background command thread polls without blocking. Dropping the
/// completion future drops the underlying runtime run handle, which cancels
/// the run.
pub struct BridgeStartedRun {
    run_id: RunId,
    completion: BridgeFuture<Result<(), RuntimeError>>,
}

impl BridgeStartedRun {
    /// Creates a started-run value from a run identity and its completion
    /// future.
    pub fn new(run_id: RunId, completion: BridgeFuture<Result<(), RuntimeError>>) -> Self {
        Self { run_id, completion }
    }

    /// Returns the started run identity.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Consumes the value and returns its run identity and completion future.
    pub fn into_parts(self) -> (RunId, BridgeFuture<Result<(), RuntimeError>>) {
        (self.run_id, self.completion)
    }
}

impl BridgeDriver for RuntimeHandle {
    fn start_app(
        &self,
        app: LuaPackage,
        plugins: Vec<LuaPackage>,
    ) -> BridgeFuture<Result<AppInstanceId, RuntimeError>> {
        let handle = self.clone();
        Box::pin(async move { RuntimeHandle::start_app(&handle, app, plugins).await })
    }

    fn stop_app(&self, instance: AppInstanceId) -> BridgeFuture<Result<(), RuntimeError>> {
        let handle = self.clone();
        Box::pin(async move {
            RuntimeHandle::stop_app(&handle, &instance)
                .await
                .map(|_report| ())
        })
    }

    fn ui_snapshot(&self, instance: &AppInstanceId) -> Result<UiSnapshot, RuntimeError> {
        RuntimeHandle::ui_snapshot(self, instance)
    }

    fn wait_ui_snapshot(
        &self,
        instance: AppInstanceId,
        seen_revision: u64,
    ) -> BridgeFuture<Result<UiSnapshot, RuntimeError>> {
        let handle = self.clone();
        Box::pin(
            async move { RuntimeHandle::wait_ui_snapshot(&handle, &instance, seen_revision).await },
        )
    }

    fn dispatch_ui_action(
        &self,
        request: UiActionRequest,
    ) -> BridgeFuture<Result<(), RuntimeError>> {
        let handle = self.clone();
        Box::pin(async move { RuntimeHandle::dispatch_ui_action(&handle, request).await })
    }

    fn ui_render_failures(
        &self,
        instance: &AppInstanceId,
    ) -> Result<Vec<UiRenderFailure>, RuntimeError> {
        RuntimeHandle::ui_render_failures(self, instance)
    }

    fn pending_interaction_snapshot(
        &self,
        instance: &AppInstanceId,
    ) -> Result<PendingInteractionSnapshot, RuntimeError> {
        RuntimeHandle::pending_interaction_snapshot(self, instance)
    }

    fn wait_pending_interaction_snapshot(
        &self,
        instance: AppInstanceId,
        seen_revision: u64,
    ) -> BridgeFuture<Result<PendingInteractionSnapshot, RuntimeError>> {
        let handle = self.clone();
        Box::pin(async move {
            RuntimeHandle::wait_pending_interaction_snapshot(&handle, &instance, seen_revision)
                .await
        })
    }

    fn resolve_interaction(
        &self,
        instance: &AppInstanceId,
        response: InteractionResponse,
    ) -> Result<InteractionResolution, RuntimeError> {
        RuntimeHandle::resolve_interaction(self, instance, response)
    }

    fn start_run(
        &self,
        instance: &AppInstanceId,
        command: String,
        input: HostValue,
    ) -> Result<BridgeStartedRun, RuntimeError> {
        let handle = RuntimeHandle::start_run(self, instance, command, input)?;
        let run_id = handle.id().clone();
        let completion = Box::pin(async move { handle.wait().await.map(|_outcome| ()) });
        Ok(BridgeStartedRun::new(run_id, completion))
    }

    fn steer_run(&self, request: RunSteerRequest) -> Result<RunSteerReceipt, RuntimeError> {
        RuntimeHandle::steer_run(self, request)
    }

    fn cancel_run(&self, run: &RunId) -> bool {
        RuntimeHandle::cancel_run(self, run)
    }

    fn wait_run_event(
        &self,
        run: RunId,
        since: RunEventSequence,
    ) -> BridgeFuture<Result<RunEventStreamOutcome, RuntimeError>> {
        let mut subscription = match RuntimeHandle::subscribe_run_events(self, &run, since) {
            Ok(subscription) => subscription,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        Box::pin(async move { Ok(subscription.next_event().await) })
    }
}

/// Rune app state that hosts the bridge's UI-thread presentation cache.
///
/// The bridge updates only the returned [`BridgePresentation`] through
/// `AppHandle::update_if` closures, so the trusted shell can own windows,
/// theme, slots and local focus/scroll/IME state beside it without giving the
/// bridge any shell authority.
pub trait BridgeUiState: 'static {
    /// Returns the presentation cache the bridge updates on the Rune UI thread.
    fn bridge_presentation_mut(&mut self) -> &mut BridgePresentation;
}

/// Why the bridge produced a diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeDiagnosticKind {
    /// Starting the submitted app failed.
    StartFailed,
    /// A start command was rejected because an instance was already active.
    StartRejected,
    /// Stopping the active instance failed.
    StopFailed,
    /// Reading or waiting for a snapshot of the active instance failed.
    SnapshotFailed,
    /// Dispatching an action failed or was rejected by the runtime.
    ActionFailed,
    /// Answering a pending interaction was rejected by the runtime.
    InteractionFailed,
    /// Starting a run failed.
    RunStartFailed,
    /// A run command was rejected by the bridge or its bounded input check.
    RunRejected,
    /// Forwarding a steer input failed in the runtime.
    RunSteerFailed,
    /// Waiting for or reading a run event stream failed.
    RunEventFailed,
    /// A run completed with an error.
    RunFailed,
    /// Transient run event sequences were dropped before the bridge read them.
    RunEventLagged,
}

/// One bounded diagnostic recorded on the Rune UI thread.
///
/// Diagnostics keep the stable runtime error code when a runtime operation
/// failed, the owning instance when known, and the readable runtime message.
/// [`BridgePresentation::diagnostics`] retains at most
/// `MAX_BRIDGE_DIAGNOSTICS` entries, oldest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeDiagnostic {
    kind: BridgeDiagnosticKind,
    code: Option<RuntimeErrorCode>,
    instance: Option<AppInstanceId>,
    message: String,
}

impl BridgeDiagnostic {
    fn start_failed(error: &RuntimeError) -> Self {
        Self {
            kind: BridgeDiagnosticKind::StartFailed,
            code: Some(error.code()),
            instance: None,
            message: error.message().to_owned(),
        }
    }

    fn start_rejected(app_id: &str) -> Self {
        Self {
            kind: BridgeDiagnosticKind::StartRejected,
            code: None,
            instance: None,
            message: format!(
                "app package {app_id} was not started: an app instance is already active"
            ),
        }
    }

    fn stop_failed(instance: AppInstanceId, error: &RuntimeError) -> Self {
        Self {
            kind: BridgeDiagnosticKind::StopFailed,
            code: Some(error.code()),
            instance: Some(instance),
            message: error.message().to_owned(),
        }
    }

    fn snapshot_failed(
        instance: AppInstanceId,
        code: Option<RuntimeErrorCode>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind: BridgeDiagnosticKind::SnapshotFailed,
            code,
            instance: Some(instance),
            message: message.into(),
        }
    }

    fn action_failed(instance: Option<AppInstanceId>, error: &RuntimeError) -> Self {
        Self {
            kind: BridgeDiagnosticKind::ActionFailed,
            code: Some(error.code()),
            instance,
            message: error.message().to_owned(),
        }
    }

    fn action_render_failed(instance: Option<AppInstanceId>, failure: &UiRenderFailure) -> Self {
        Self {
            kind: BridgeDiagnosticKind::ActionFailed,
            code: Some(failure.error().code()),
            instance,
            message: format!(
                "the action committed but rendering view `{}` failed: {}",
                failure.contribution_id(),
                failure.error().message()
            ),
        }
    }

    fn interaction_failed(instance: Option<AppInstanceId>, error: &RuntimeError) -> Self {
        Self {
            kind: BridgeDiagnosticKind::InteractionFailed,
            code: Some(error.code()),
            instance,
            message: error.message().to_owned(),
        }
    }

    fn run_start_failed(instance: Option<AppInstanceId>, error: &RuntimeError) -> Self {
        Self {
            kind: BridgeDiagnosticKind::RunStartFailed,
            code: Some(error.code()),
            instance,
            message: error.message().to_owned(),
        }
    }

    fn run_rejected(instance: Option<AppInstanceId>, message: impl Into<String>) -> Self {
        Self {
            kind: BridgeDiagnosticKind::RunRejected,
            code: None,
            instance,
            message: message.into(),
        }
    }

    fn run_steer_failed(instance: Option<AppInstanceId>, error: &RuntimeError) -> Self {
        Self {
            kind: BridgeDiagnosticKind::RunSteerFailed,
            code: Some(error.code()),
            instance,
            message: error.message().to_owned(),
        }
    }

    fn run_event_failed(instance: AppInstanceId, error: &RuntimeError) -> Self {
        Self {
            kind: BridgeDiagnosticKind::RunEventFailed,
            code: Some(error.code()),
            instance: Some(instance),
            message: error.message().to_owned(),
        }
    }

    fn run_failed(instance: AppInstanceId, error: &RuntimeError) -> Self {
        Self {
            kind: BridgeDiagnosticKind::RunFailed,
            code: Some(error.code()),
            instance: Some(instance),
            message: error.message().to_owned(),
        }
    }

    fn run_lagged(instance: AppInstanceId, skipped: u64) -> Self {
        Self {
            kind: BridgeDiagnosticKind::RunEventLagged,
            code: None,
            instance: Some(instance),
            message: format!("{skipped} transient run events were dropped"),
        }
    }

    /// Returns the diagnostic category.
    pub const fn kind(&self) -> BridgeDiagnosticKind {
        self.kind
    }

    /// Returns the stable runtime error code when a runtime operation failed.
    pub const fn runtime_code(&self) -> Option<RuntimeErrorCode> {
        self.code
    }

    /// Returns the app instance the diagnostic refers to, when known.
    pub fn instance_id(&self) -> Option<&AppInstanceId> {
        self.instance.as_ref()
    }

    /// Returns the readable diagnostic message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Lifecycle state of the app instance selected by the bridge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BridgeStatus {
    /// No app instance is started or selected.
    #[default]
    Idle,
    /// A start command is running on the background command thread.
    Starting,
    /// An app instance is active and its snapshots are watched.
    Running(AppInstanceId),
    /// The active instance is being stopped and its snapshot watcher has been cancelled.
    Stopping(AppInstanceId),
}

impl BridgeStatus {
    /// Returns the app instance carried by a running or stopping status.
    pub fn instance_id(&self) -> Option<&AppInstanceId> {
        match self {
            Self::Running(instance) | Self::Stopping(instance) => Some(instance),
            Self::Idle | Self::Starting => None,
        }
    }
}

/// Presentation-only state cached on the Rune UI thread.
///
/// The bridge replaces the owned [`UiSnapshot`] with the latest newer revision,
/// clears it on stop, instance failure and shutdown, and appends bounded
/// diagnostics. Each accepted snapshot is reconciled into the local
/// [`PresentationState`] (controlled text input drafts, caret, selection, IME
/// composition and per-node interaction guards) and bridge diagnostics release
/// pending action guards. Contributions that disappear from a newer non-empty
/// snapshot leave one host-owned [`ContributionPlaceholder`] each; reloading
/// the contribution id, an empty snapshot and any stop or failure clear those
/// placeholders. Removed nodes and contributions drop their local editors,
/// drafts, composition and pending guards immediately, and a removed focused
/// editor requests a blur from the UI update path.
///
/// The cache also retains at most one [`RunPresentation`] for the active
/// instance: its generic lifecycle state, bounded transient event views,
/// bounded accumulated stream text, lag counter and last steer receipt. The
/// presentation is cleared when the instance stops, fails or is replaced,
/// when a new run starts and on shutdown; events and commands for another run
/// or instance are fenced. Two host-owned controlled [`TextEdit`] drafts hold
/// the shell's run command and steer input and are cleared with the run
/// presentation. The value is owned presentation data: it carries no runtime
/// lock, plugin context, Lua state, capability object or frontend window
/// handle. The UI's view function maps [`BridgePresentation::snapshot`] with
/// `map_snapshot_with_state`/`map_view_with_state` on the UI thread.
#[derive(Debug, Default)]
pub struct BridgePresentation {
    status: BridgeStatus,
    snapshot: Option<UiSnapshot>,
    diagnostics: Vec<BridgeDiagnostic>,
    inputs: PresentationState,
    placeholders: Vec<ContributionPlaceholder>,
    interactions: Vec<PendingInteraction>,
    interaction_revision: u64,
    pending_resolutions: std::cell::RefCell<BTreeSet<InteractionToken>>,
    run: Option<RunPresentation>,
    run_command_draft: TextEdit,
    run_steer_draft: TextEdit,
    pending_run_command: Option<String>,
    pending_run_steer: Option<String>,
}

impl BridgePresentation {
    /// Returns the last lifecycle status applied on the UI thread.
    pub const fn status(&self) -> &BridgeStatus {
        &self.status
    }

    /// Returns whether the bridge status is [`BridgeStatus::Running`].
    pub fn is_running(&self) -> bool {
        matches!(self.status, BridgeStatus::Running(_))
    }

    /// Returns the active app instance when the status is running.
    pub fn active_instance(&self) -> Option<&AppInstanceId> {
        match &self.status {
            BridgeStatus::Running(instance) => Some(instance),
            _ => None,
        }
    }

    /// Returns the cached committed snapshot of the active instance, if any.
    pub fn snapshot(&self) -> Option<&UiSnapshot> {
        self.snapshot.as_ref()
    }

    /// Returns the bounded diagnostics, oldest first.
    pub fn diagnostics(&self) -> &[BridgeDiagnostic] {
        &self.diagnostics
    }

    /// Returns the most recent diagnostic, if any.
    pub fn last_diagnostic(&self) -> Option<&BridgeDiagnostic> {
        self.diagnostics.last()
    }

    /// Returns the local presentation state reconciled with the cached snapshot.
    pub fn presentation_state(&self) -> &PresentationState {
        &self.inputs
    }

    /// Returns the host-owned placeholders retained for contributions that
    /// disappeared from newer snapshots, oldest retirement first.
    ///
    /// Placeholders contain only the removed contribution id, its former slot
    /// and its former slot position. They carry no semantic tree, title, node
    /// key or action handler from the removed view.
    pub fn placeholders(&self) -> &[ContributionPlaceholder] {
        &self.placeholders
    }

    /// Returns the pending interaction requests of the active instance.
    ///
    /// The bounded list is ordered by runtime request identity, oldest first,
    /// and each view carries the opaque revocable token the trusted shell must
    /// present to answer it. Views are owned presentation data; they hold no
    /// runtime table, Lua state, capability object or window handle. The list
    /// is cleared on stop, instance failure and shutdown, and a newer pending
    /// snapshot replaces it.
    pub fn pending_interactions(&self) -> &[PendingInteraction] {
        &self.interactions
    }

    /// Returns the oldest pending interaction request, which the trusted shell
    /// presents as its modal dialog.
    pub fn active_interaction(&self) -> Option<&PendingInteraction> {
        self.interactions.first()
    }

    /// Returns whether a resolution for `token` is already queued on the
    /// bridge command thread from this UI.
    pub fn interaction_resolution_pending(&self, token: InteractionToken) -> bool {
        self.pending_resolutions.borrow().contains(&token)
    }

    pub(crate) fn mark_interaction_resolution_pending(&self, token: InteractionToken) -> bool {
        self.pending_resolutions.borrow_mut().insert(token)
    }

    pub(crate) fn release_interaction_resolution(&self, token: InteractionToken) {
        let _removed = self.pending_resolutions.borrow_mut().remove(&token);
    }

    /// Returns the revision of the last applied pending interaction snapshot.
    pub const fn interaction_revision(&self) -> u64 {
        self.interaction_revision
    }

    /// Returns the presented run of the active instance, if any.
    ///
    /// A run presentation whose instance no longer matches the active running
    /// instance is never returned.
    pub fn run(&self) -> Option<&RunPresentation> {
        self.run
            .as_ref()
            .filter(|run| self.status.instance_id() == Some(run.instance_id()) && self.is_running())
    }

    /// Returns the active run identity, when a run is presented for the
    /// active running instance.
    pub fn active_run_id(&self) -> Option<&RunId> {
        self.run().map(RunPresentation::run_id)
    }

    /// Returns the host-owned run command draft editor.
    pub fn run_command_draft(&self) -> &TextEdit {
        &self.run_command_draft
    }

    /// Returns the host-owned run steer draft editor.
    pub fn run_steer_draft(&self) -> &TextEdit {
        &self.run_steer_draft
    }

    /// Returns the current run steer draft text.
    pub fn run_steer_draft_text(&self) -> &str {
        &self.run_steer_draft.text
    }

    /// Returns the current run command draft text.
    pub fn run_command_draft_text(&self) -> &str {
        &self.run_command_draft.text
    }

    pub(crate) fn run_command_draft_mut(&mut self) -> &mut TextEdit {
        &mut self.run_command_draft
    }

    pub(crate) fn run_steer_draft_mut(&mut self) -> &mut TextEdit {
        &mut self.run_steer_draft
    }

    fn clear_run_steer_draft(&mut self) {
        self.pending_run_steer = None;
        clear_text_edit(&mut self.run_steer_draft);
    }

    pub(crate) fn mark_run_command_submitted(&mut self, draft: String) {
        self.pending_run_command = Some(draft);
    }

    pub(crate) fn mark_run_steer_submitted(&mut self, draft: String) {
        self.pending_run_steer = Some(draft);
    }

    fn clear_run_pending_submissions(&mut self) {
        self.pending_run_command = None;
        self.pending_run_steer = None;
    }

    fn settle_run_command_submission(&mut self) {
        if let Some(submitted) = self.pending_run_command.take() {
            consume_submitted_draft(&mut self.run_command_draft, &submitted);
        }
    }

    fn settle_run_steer_submission(&mut self) {
        if let Some(submitted) = self.pending_run_steer.take() {
            consume_submitted_draft(&mut self.run_steer_draft, &submitted);
        }
    }

    pub(crate) fn presentation_state_mut(&mut self) -> &mut PresentationState {
        &mut self.inputs
    }

    pub(crate) fn action_scope(&self) -> ActionScope {
        match (&self.status, &self.snapshot) {
            (BridgeStatus::Running(instance), Some(snapshot))
                if snapshot.instance_id() == instance =>
            {
                ActionScope::running(instance, Some(snapshot.revision()))
            }
            (BridgeStatus::Running(instance), _) => ActionScope::running(instance, None),
            _ => ActionScope::idle(),
        }
    }

    #[cfg(test)]
    /// Builds a presentation cache for shell unit tests without a bridge thread.
    pub(crate) fn for_test(status: BridgeStatus, snapshot: Option<UiSnapshot>) -> Self {
        let mut inputs = PresentationState::default();
        inputs.reconcile(snapshot.as_ref());
        Self {
            status,
            snapshot,
            diagnostics: Vec::new(),
            inputs,
            placeholders: Vec::new(),
            interactions: Vec::new(),
            interaction_revision: 0,
            pending_resolutions: std::cell::RefCell::new(BTreeSet::new()),
            run: None,
            run_command_draft: TextEdit::default(),
            run_steer_draft: TextEdit::default(),
            pending_run_command: None,
            pending_run_steer: None,
        }
    }

    fn clear_interactions(&mut self) -> bool {
        let changed = !self.interactions.is_empty();
        self.interactions.clear();
        self.interaction_revision = 0;
        self.pending_resolutions.borrow_mut().clear();
        changed
    }

    fn reconcile_placeholders(&mut self, next: &UiSnapshot) {
        let same_instance = self
            .snapshot
            .as_ref()
            .is_some_and(|current| current.instance_id() == next.instance_id());
        let previous_views = if same_instance {
            match &self.snapshot {
                Some(current) if snapshot_is_renderable(current) => {
                    let mut slot_indices = BTreeMap::new();
                    current
                        .views()
                        .iter()
                        .map(|view| {
                            let next_index = slot_indices.entry(view.slot()).or_insert(0);
                            let slot_index = *next_index;
                            *next_index += 1;
                            (view.contribution_id().clone(), view.slot(), slot_index)
                        })
                        .collect::<Vec<_>>()
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        if !same_instance {
            self.placeholders.clear();
        }
        if !snapshot_is_renderable(next) {
            return;
        }
        if next.views().is_empty() {
            self.placeholders.clear();
            return;
        }
        let present: BTreeSet<UiContributionId> = next
            .views()
            .iter()
            .map(|view| view.contribution_id().clone())
            .collect();
        self.placeholders
            .retain(|placeholder| !present.contains(&placeholder.contribution_id));
        for (contribution_id, slot, slot_index) in previous_views {
            if present.contains(&contribution_id)
                || self
                    .placeholders
                    .iter()
                    .any(|placeholder| placeholder.contribution_id == contribution_id)
            {
                continue;
            }
            if self.placeholders.len() == MAX_RETAINED_PLACEHOLDERS {
                let _dropped = self.placeholders.remove(0);
            }
            self.placeholders.push(ContributionPlaceholder::new(
                contribution_id,
                slot,
                slot_index,
            ));
        }
    }

    fn apply(&mut self, update: PresentationUpdate, tx: &mut Tx) -> bool {
        let mut changed = false;
        let previous_status = self.status.clone();
        if let Some(status) = update.status {
            let previous_instance = previous_status.instance_id().cloned();
            let next_instance = status.instance_id().cloned();
            if self.status != status {
                self.status = status;
                changed = true;
            }
            if !matches!(self.status, BridgeStatus::Running(_)) {
                if !self.placeholders.is_empty() {
                    self.placeholders.clear();
                    changed = true;
                }
                changed |= self.clear_interactions();
                changed |= self.clear_run(tx);
            } else {
                if previous_instance != next_instance {
                    changed |= self.clear_interactions();
                    changed |= self.clear_run(tx);
                }
            }
        }
        match update.snapshot {
            SnapshotUpdate::None => {}
            SnapshotUpdate::Clear => {
                if self.snapshot.take().is_some() {
                    changed = true;
                }
                if !self.placeholders.is_empty() {
                    self.placeholders.clear();
                    changed = true;
                }
                self.inputs.reconcile(None);
                if self.inputs.take_focus_lost() {
                    tx.blur();
                }
            }
            SnapshotUpdate::Set(snapshot) => {
                let active = self.active_instance() == Some(snapshot.instance_id());
                let stale = self.snapshot.as_ref().is_some_and(|current| {
                    current.instance_id() == snapshot.instance_id()
                        && current.revision() >= snapshot.revision()
                });
                if active && !stale {
                    self.reconcile_placeholders(&snapshot);
                    self.snapshot = Some(snapshot);
                    changed = true;
                    let snapshot = self.snapshot.as_ref();
                    self.inputs.reconcile(snapshot);
                    if self.inputs.take_focus_lost() {
                        tx.blur();
                    }
                }
            }
        }
        let had_diagnostics = !update.diagnostics.is_empty();
        let mut interaction_failed = false;
        let mut run_submission_rejected = false;
        for diagnostic in update.diagnostics {
            if diagnostic.kind() == BridgeDiagnosticKind::InteractionFailed {
                interaction_failed = true;
            }
            if matches!(
                diagnostic.kind(),
                BridgeDiagnosticKind::RunRejected
                    | BridgeDiagnosticKind::RunStartFailed
                    | BridgeDiagnosticKind::RunSteerFailed
            ) {
                run_submission_rejected = true;
            }
            if self.diagnostics.len() == MAX_BRIDGE_DIAGNOSTICS {
                let _dropped = self.diagnostics.remove(0);
            }
            self.diagnostics.push(diagnostic);
            changed = true;
        }
        let mut interaction_revised = false;
        match update.interactions {
            InteractionUpdate::None => {}
            InteractionUpdate::Clear => {
                interaction_revised = true;
                changed |= self.clear_interactions();
            }
            InteractionUpdate::Set(snapshot) => {
                let active = self.active_instance() == Some(snapshot.instance_id());
                if active && snapshot.revision() >= self.interaction_revision {
                    let interactions: Vec<PendingInteraction> = snapshot
                        .interactions()
                        .iter()
                        .take(MAX_PRESENTED_INTERACTIONS)
                        .cloned()
                        .collect();
                    if interactions != self.interactions
                        || snapshot.revision() != self.interaction_revision
                    {
                        interaction_revised = true;
                        self.interactions = interactions;
                        self.interaction_revision = snapshot.revision();
                        changed = true;
                    }
                }
            }
        }
        if interaction_revised || interaction_failed {
            self.pending_resolutions.borrow_mut().clear();
        }
        match update.run {
            RunUpdate::None => {}
            RunUpdate::Clear => {
                changed |= self.clear_run_presentation();
            }
            RunUpdate::Start {
                instance,
                run_id,
                state,
                events,
                stream_text,
                lagged,
                closed,
                receipt,
            } => {
                if self.active_instance() == Some(&instance) {
                    let blur = self.run_command_draft.focused || self.run_steer_draft.focused;
                    self.settle_run_command_submission();
                    self.clear_run_steer_draft();
                    if blur {
                        tx.blur();
                    }
                    let mut presentation = RunPresentation::start(instance, run_id);
                    let _changed = presentation.apply_state(state);
                    for event in events {
                        let _changed = presentation.push_view(event);
                    }
                    let _changed = presentation.append_stream_text(&stream_text);
                    let _changed = presentation.add_lagged(lagged);
                    if let Some(receipt) = receipt {
                        let _changed = presentation.set_receipt(receipt);
                    }
                    if closed {
                        let _changed = presentation.mark_closed();
                    }
                    self.run = Some(presentation);
                    changed = true;
                }
            }
            RunUpdate::Apply {
                instance,
                run_id,
                state,
                events,
                stream_text,
                lagged_add,
                closed,
                receipt,
            } => {
                if self.active_instance() == Some(&instance) {
                    if let Some(run) = self
                        .run
                        .as_mut()
                        .filter(|run| run.instance_id() == &instance && run.run_id() == &run_id)
                    {
                        let mut run_changed = false;
                        if let Some(state) = state {
                            run_changed |= run.apply_state(state);
                        }
                        for event in events {
                            run_changed |= run.push_view(event);
                        }
                        if !stream_text.is_empty() {
                            run_changed |= run.append_stream_text(&stream_text);
                        }
                        if lagged_add > 0 {
                            run_changed |= run.add_lagged(lagged_add);
                        }
                        if closed {
                            run_changed |= run.mark_closed();
                        }
                        if let Some(receipt) = receipt {
                            run_changed |= run.set_receipt(receipt);
                            self.settle_run_steer_submission();
                        }
                        changed |= run_changed;
                    }
                }
            }
        }
        if had_diagnostics {
            self.inputs.clear_pending_actions();
        }
        if run_submission_rejected {
            self.clear_run_pending_submissions();
        }
        for settlement in update.settled_actions {
            changed |= self.inputs.settle_action(settlement.token);
            if settlement.succeeded {
                self.inputs.settle_submitted_draft(settlement.token);
            } else {
                self.inputs.discard_submitted_draft(settlement.token);
            }
        }
        changed
    }

    fn clear_run_presentation(&mut self) -> bool {
        self.run.take().is_some()
    }

    fn clear_run(&mut self, tx: &mut Tx) -> bool {
        let mut changed = self.clear_run_presentation();
        self.clear_run_pending_submissions();
        let blur = self.run_command_draft.focused || self.run_steer_draft.focused;
        let had_draft = !self.run_command_draft.text.is_empty()
            || !self.run_steer_draft.text.is_empty()
            || blur;
        clear_text_edit(&mut self.run_command_draft);
        clear_text_edit(&mut self.run_steer_draft);
        if blur {
            tx.blur();
        }
        changed |= had_draft;
        changed
    }
}

fn clear_text_edit(edit: &mut TextEdit) {
    if !edit.text.is_empty() {
        edit.replace_text("");
    }
    edit.set_selection(0, 0);
}

fn consume_submitted_draft(edit: &mut TextEdit, submitted: &str) {
    if edit.text == submitted {
        clear_text_edit(edit);
        return;
    }
    if submitted.is_empty() || !edit.text.starts_with(submitted) {
        return;
    }
    let prefix_len = submitted.len();
    let rest = edit.text[prefix_len..].to_owned();
    let anchor = clamp_text_boundary(&rest, edit.anchor.saturating_sub(prefix_len));
    let focus = clamp_text_boundary(&rest, edit.focus.saturating_sub(prefix_len));
    edit.replace_text(rest);
    edit.set_selection(anchor, focus);
}

fn clamp_text_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn snapshot_is_renderable(snapshot: &UiSnapshot) -> bool {
    if snapshot.protocol_version() != UiProtocolVersion::CURRENT {
        return false;
    }
    let mut seen = BTreeSet::new();
    snapshot
        .views()
        .iter()
        .all(|view| seen.insert(view.contribution_id()))
}

#[derive(Default)]
enum SnapshotUpdate {
    #[default]
    None,
    Set(UiSnapshot),
    Clear,
}

#[derive(Default)]
enum InteractionUpdate {
    #[default]
    None,
    Set(PendingInteractionSnapshot),
    Clear,
}

/// Bounded run presentation delta accumulated in the latest-wins outbox.
#[derive(Default)]
enum RunUpdate {
    #[default]
    None,
    Clear,
    Start {
        instance: AppInstanceId,
        run_id: RunId,
        state: RunState,
        events: Vec<RunEventView>,
        stream_text: String,
        lagged: u64,
        closed: bool,
        receipt: Option<RunSteerReceipt>,
    },
    Apply {
        instance: AppInstanceId,
        run_id: RunId,
        state: Option<RunState>,
        events: Vec<RunEventView>,
        stream_text: String,
        lagged_add: u64,
        closed: bool,
        receipt: Option<RunSteerReceipt>,
    },
}

/// One completed background action settlement applied on the Rune UI thread.
#[derive(Clone, Copy)]
pub(crate) struct ActionSettlement {
    pub(crate) token: UiActionToken,
    pub(crate) succeeded: bool,
}

struct PresentationUpdate {
    status: Option<BridgeStatus>,
    snapshot: SnapshotUpdate,
    interactions: InteractionUpdate,
    run: RunUpdate,
    diagnostics: Vec<BridgeDiagnostic>,
    settled_actions: Vec<ActionSettlement>,
}

/// Why a non-blocking bridge submission was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeSubmitError {
    /// The bounded queue is full; the caller may retry later.
    Full,
    /// The bridge has shut down or its command thread is closed.
    Closed,
}

impl fmt::Display for BridgeSubmitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => formatter.write_str("the bridge queue is full"),
            Self::Closed => formatter.write_str("the runtime bridge is closed"),
        }
    }
}

impl std::error::Error for BridgeSubmitError {}

/// Why the bridge command thread could not be started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeStartError {
    message: String,
}

impl BridgeStartError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the readable start failure message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for BridgeStartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for BridgeStartError {}

/// Bounded capacities for the bridge command and action channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeConfig {
    command_capacity: usize,
    action_capacity: usize,
}

impl BridgeConfig {
    /// Creates a configuration with the requested bounded capacities.
    ///
    /// A zero capacity is clamped to one so a bounded channel always accepts
    /// at least one pending message.
    pub fn new(command_capacity: usize, action_capacity: usize) -> Self {
        Self {
            command_capacity: command_capacity.max(1),
            action_capacity: action_capacity.max(1),
        }
    }

    /// Returns the bounded command queue capacity.
    pub const fn command_capacity(&self) -> usize {
        self.command_capacity
    }

    /// Returns the bounded action queue capacity.
    pub const fn action_capacity(&self) -> usize {
        self.action_capacity
    }
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            command_capacity: DEFAULT_COMMAND_CAPACITY,
            action_capacity: DEFAULT_ACTION_CAPACITY,
        }
    }
}

/// Bounded, cloneable queue for UI action requests.
///
/// It implements the presentation layer's [`UiActionSink`] so Rune event
/// handlers can enqueue with [`UiActionSink::submit`] without blocking. A full
/// or closed queue rejects immediately; callers that need the rejection status
/// use [`UiActionQueue::try_submit`]. The background command thread drains
/// accepted requests in order and awaits one dispatch at a time. Every
/// accepted request is stamped with the snapshot instance and revision current
/// at submission; stale-scope requests are discarded when the snapshot,
/// contribution, instance or queue lifecycle changes.
#[derive(Clone)]
pub struct UiActionQueue {
    shared: Arc<ActionQueueShared>,
    wake: Arc<WakeState>,
    capacity: usize,
}

struct QueuedAction {
    request: UiActionRequest,
    scope: ActionScope,
}

#[derive(Default)]
struct ActionQueueState {
    entries: VecDeque<QueuedAction>,
    scope: ActionScope,
}

struct ActionQueueShared {
    state: Mutex<ActionQueueState>,
}

impl UiActionQueue {
    fn new(wake: Arc<WakeState>, capacity: usize) -> Self {
        Self {
            shared: Arc::new(ActionQueueShared {
                state: Mutex::new(ActionQueueState::default()),
            }),
            wake,
            capacity,
        }
    }

    /// Returns the bounded action queue capacity.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns how many action requests are pending in the queue.
    ///
    /// An in-flight request already taken by the background command thread is
    /// not counted.
    pub fn pending_len(&self) -> usize {
        lock(&self.shared.state).entries.len()
    }

    /// Discards every pending queued action request without executing it.
    ///
    /// An in-flight dispatch already taken by the background command thread is
    /// unaffected; runtime token authorization still decides that request.
    /// Later submissions remain accepted against the current action scope.
    pub fn clear(&self) {
        lock(&self.shared.state).entries.clear();
    }

    /// Enqueues one action request without blocking.
    ///
    /// Returns [`BridgeSubmitError::Full`] when the bounded queue is full and
    /// [`BridgeSubmitError::Closed`] after the bridge has shut down.
    pub fn try_submit(&self, request: UiActionRequest) -> Result<(), BridgeSubmitError> {
        if self.wake.is_shutdown() {
            return Err(BridgeSubmitError::Closed);
        }
        {
            let mut state = lock(&self.shared.state);
            if state.entries.len() >= self.capacity {
                return Err(BridgeSubmitError::Full);
            }
            let scope = state.scope.clone();
            state.entries.push_back(QueuedAction { request, scope });
        }
        self.wake.wake();
        Ok(())
    }

    pub(crate) fn try_take_current(&self) -> Option<UiActionRequest> {
        let mut state = lock(&self.shared.state);
        loop {
            let entry = state.entries.pop_front()?;
            if entry.scope == state.scope {
                return Some(entry.request);
            }
        }
    }

    pub(crate) fn set_scope(&self, scope: ActionScope) {
        let mut state = lock(&self.shared.state);
        if state.scope == scope {
            return;
        }
        state.scope = scope;
        let current = state.scope.clone();
        state.entries.retain(|entry| entry.scope == current);
    }

    pub(crate) fn clear_scope_if(&self, expected: &ActionScope) {
        let mut state = lock(&self.shared.state);
        if state.scope != *expected {
            return;
        }
        state.entries.clear();
        state.scope = ActionScope::idle();
    }
}

/// Enqueues best-effort through the infallible presentation sink.
///
/// The #19 [`UiActionSink`] contract returns no status, so a full or closed
/// queue drops this request; callers that need the rejection use
/// [`UiActionQueue::try_submit`].
impl UiActionSink for UiActionQueue {
    fn submit(&self, request: UiActionRequest) {
        let _result = self.try_submit(request);
    }

    fn submit_accepted(&self, request: UiActionRequest) -> bool {
        self.try_submit(request).is_ok()
    }
}

struct CommandSender {
    sender: SyncSender<BridgeCommand>,
    wake: Arc<WakeState>,
}

impl CommandSender {
    fn try_send(&self, command: BridgeCommand) -> Result<(), BridgeSubmitError> {
        if self.wake.is_shutdown() {
            return Err(BridgeSubmitError::Closed);
        }
        match self.sender.try_send(command) {
            Ok(()) => {
                self.wake.wake();
                Ok(())
            }
            Err(TrySendError::Full(_command)) => Err(BridgeSubmitError::Full),
            Err(TrySendError::Disconnected(_command)) => Err(BridgeSubmitError::Closed),
        }
    }
}

/// Cloneable presentation bridge between the Rune UI thread and `freya-runtime`.
///
/// Construction starts one named background `std::thread`; the UI thread only
/// submits bounded commands or actions and later applies the cached snapshot
/// through [`BridgeUiState`]. No method on this type calls the runtime or Lua
/// or awaits a future.
pub struct RuntimeBridge {
    commands: CommandSender,
    actions: UiActionQueue,
    wake: Arc<WakeState>,
    thread: Option<JoinHandle<()>>,
}

impl RuntimeBridge {
    /// Starts the bridge against a real [`RuntimeHandle`].
    ///
    /// # Errors
    ///
    /// Returns [`BridgeStartError`] when the background command thread cannot
    /// be spawned.
    pub fn new<S: BridgeUiState>(
        app: AppHandle<S>,
        runtime: RuntimeHandle,
        config: BridgeConfig,
    ) -> Result<Self, BridgeStartError> {
        Self::with_driver(app, Arc::new(runtime), config)
    }

    /// Starts the bridge against an explicit [`BridgeDriver`].
    ///
    /// This is the seam for deterministic frontend-adapter tests; production
    /// composition roots use [`RuntimeBridge::new`] with a `RuntimeHandle`.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeStartError`] when the background command thread cannot
    /// be spawned.
    pub fn with_driver<S: BridgeUiState>(
        app: AppHandle<S>,
        driver: Arc<dyn BridgeDriver>,
        config: BridgeConfig,
    ) -> Result<Self, BridgeStartError> {
        let (command_tx, command_rx) = sync_channel(config.command_capacity());
        let wake = Arc::new(WakeState::default());
        let actions = UiActionQueue::new(Arc::clone(&wake), config.action_capacity());
        let thread =
            worker::spawn_worker(app, driver, command_rx, actions.clone(), Arc::clone(&wake))?;
        Ok(Self {
            commands: CommandSender {
                sender: command_tx,
                wake: Arc::clone(&wake),
            },
            actions,
            wake,
            thread: Some(thread),
        })
    }

    /// Submits a non-blocking start command for one app and its private plugins.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the command queue is full and
    /// [`BridgeSubmitError::Closed`] when the bridge is shut down.
    pub fn start_app(
        &self,
        app: LuaPackage,
        plugins: Vec<LuaPackage>,
    ) -> Result<(), BridgeSubmitError> {
        self.commands
            .try_send(BridgeCommand::Start { app, plugins })
    }

    /// Submits a non-blocking command to stop the current app instance.
    ///
    /// Stopping an idle bridge is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the command queue is full and
    /// [`BridgeSubmitError::Closed`] when the bridge is shut down.
    pub fn stop_app(&self) -> Result<(), BridgeSubmitError> {
        self.commands.try_send(BridgeCommand::Stop)
    }

    /// Submits a non-blocking command resolving one pending interaction for
    /// `instance` with an opaque token and closed decision.
    ///
    /// The token is the runtime-issued value from a delivered pending view and
    /// the payload is empty (`HostValue::Null`). The background command thread
    /// validates that `instance` is still active and forwards the response to
    /// `RuntimeHandle::resolve_interaction`; the runtime rejects unknown,
    /// forged, foreign, stale, revoked and answered tokens before any waiter
    /// observes a decision. The UI thread only enqueues this bounded command
    /// and never calls the runtime or Lua.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the command queue is full and
    /// [`BridgeSubmitError::Closed`] when the bridge is shut down.
    pub fn resolve_interaction(
        &self,
        instance: AppInstanceId,
        token: freya_runtime::InteractionToken,
        decision: freya_runtime::ApprovalDecision,
    ) -> Result<(), BridgeSubmitError> {
        self.commands.try_send(BridgeCommand::ResolveInteraction {
            instance,
            token,
            decision,
        })
    }

    /// Submits a non-blocking command starting one app command as a run on
    /// `instance`.
    ///
    /// The bridge command thread validates that `instance` is still the active
    /// running instance and that the command name and bounded input satisfy
    /// the host run bounds before calling [`BridgeDriver::start_run`]. A stale
    /// or foreign instance is ignored without affecting the current instance.
    /// Starting a new run replaces the presented terminal run of the same
    /// instance and is rejected with a diagnostic while a non-terminal run is
    /// already active.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the command queue is full and
    /// [`BridgeSubmitError::Closed`] when the bridge is shut down.
    pub fn start_run(
        &self,
        instance: AppInstanceId,
        command: String,
        input: HostValue,
    ) -> Result<(), BridgeSubmitError> {
        self.commands.try_send(BridgeCommand::StartRun {
            instance,
            command,
            input,
        })
    }

    /// Submits a non-blocking command queueing steer `input` for one run.
    ///
    /// The bridge validates that `instance` is active and that `run` is the
    /// current non-terminal running run before forwarding a
    /// [`RunSteerRequest`] to [`BridgeDriver::steer_run`]. Stale or foreign
    /// targets are ignored; a runtime rejection (for example a full input
    /// queue) becomes a bounded diagnostic.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the command queue is full and
    /// [`BridgeSubmitError::Closed`] when the bridge is shut down.
    pub fn steer_run(
        &self,
        instance: AppInstanceId,
        run: RunId,
        input: HostValue,
    ) -> Result<(), BridgeSubmitError> {
        self.commands.try_send(BridgeCommand::SteerRun {
            instance,
            run,
            input,
        })
    }

    /// Submits a non-blocking command cancelling one run.
    ///
    /// The bridge validates that `instance` is active and `run` is the current
    /// run before forwarding [`BridgeDriver::cancel_run`]. Cancelling an idle
    /// bridge, a stale run or an already terminal run is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the command queue is full and
    /// [`BridgeSubmitError::Closed`] when the bridge is shut down.
    pub fn cancel_run(&self, instance: AppInstanceId, run: RunId) -> Result<(), BridgeSubmitError> {
        self.commands
            .try_send(BridgeCommand::CancelRun { instance, run })
    }

    /// Returns a cloneable handle to the bounded action queue.
    pub fn action_queue(&self) -> UiActionQueue {
        self.actions.clone()
    }

    /// Shuts down the command thread and waits for it to exit.
    ///
    /// The call signals shutdown, wakes any pending driver wait, drops any
    /// in-flight operation future and clears the presentation cache. It never
    /// waits for pending runtime work to complete, so it cannot deadlock on a
    /// blocked runtime operation. Calling it more than once is a no-op.
    pub fn shutdown(&mut self) {
        self.wake.request_shutdown();
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

impl Drop for RuntimeBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}
