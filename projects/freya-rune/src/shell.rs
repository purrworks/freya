//! Trusted host-owned Rune shell, window configuration and semantic slot composition.
//!
//! The desktop adapter owns native authority: window title, size, appearance, host
//! chrome and the fixed layout regions that correspond to the four authorized
//! [`UiSlot`](freya_runtime::UiSlot) values (`main`, `sidebar`, `panel` and
//! `status`). Lua packages never receive a window, shell, menu or dialog handle;
//! they only contribute validated semantic trees that are mapped inside those
//! slots. The initial native window appearance and every rendered slot tree use
//! the same closed [`UiAppearance`] token palette: light and dark chrome share
//! `rune::tok` theme, surface, text and accent tokens, and switching appearance
//! updates the native color scheme and re-renders host chrome and slot trees
//! immediately.
//!
//! # Shell layout and slots
//!
//! Shell composition builds one Rune element tree from the cached
//! [`BridgePresentation`] and shell state:
//!
//! ```text
//! root (application, host window title)
//! |-- chrome (banner): host title, launcher navigation, appearance toggle, stop
//! |-- body (workspace)
//! |   |-- sidebar slot (complementary)
//! |   |-- main slot (main)
//! |   `-- panel slot (region)
//! `-- footer (contentinfo): host bridge status, last diagnostic, status slot (region)
//! ```
//!
//! Every slot is always present and renders host-owned placeholder text when it
//! has no committed views. For one slot, committed views are composed in the
//! snapshot's deterministic display order; each view gets a host-owned wrapper
//! keyed by the slot and contribution id (with the contribution id escaped the
//! same way as semantic node keys), an optional host title label and the mapped
//! semantic tree. Host keys live in the `freya-shell:` namespace, separate from
//! the package-scoped `freya:<contribution id>:<node key>` namespace, so a package
//! contribution cannot collide with host chrome.
//!
//! Snapshots that are missing, carry an unsupported protocol version, belong to
//! another instance or repeat a contribution id are not mapped: the shell keeps
//! its chrome and shows a host-owned placeholder instead of publishing stale or
//! unauthenticated content.
//!
//! # Unload placeholders and revoked-action cleanup
//!
//! When a previously rendered contribution disappears from a newer snapshot,
//! the bridge records one host-owned
//! [`ContributionPlaceholder`](crate::ContributionPlaceholder) for that
//! contribution and slot. Slot composition keeps live views in snapshot display
//! order and inserts the placeholder near the removed view's former slot
//! position with a host key in the `freya-shell:` namespace; it never keeps the
//! removed view's tree, title, labels, node keys or action handlers. Reloading
//! the same contribution id clears the placeholder, while an empty snapshot,
//! stop, start failure or instance failure clears every placeholder so the
//! empty slot host placeholder returns. Queued actions are stamped with the
//! snapshot instance and revision current at submission and discarded when a
//! newer snapshot, contribution removal, stop or queue clear makes them stale;
//! in-flight stale or revoked tokens become bounded diagnostics instead of
//! resurrecting removed views. Reconciling the cached presentation state drops
//! removed editors, drafts, selections, IME composition, focus, checkbox and
//! select guards, and blurs a removed focused editor.
//!
//! # Host navigation, launch, stop and run controls
//!
//! [`ShellConfig`] holds the host window title, size, initial [`UiAppearance`] and
//! optional [`ShellApp`] launcher entries. [`ShellState`] exposes the launcher
//! list ([`ShellState::apps`]), the cached lifecycle status
//! ([`ShellState::status`]), the active instance identity
//! ([`ShellState::active_instance`]) and cached bridge diagnostics
//! ([`ShellState::diagnostics`]). Its [`ShellState::launch_app`] and
//! [`ShellState::stop_app`] entry points route through [`ShellController`] onto
//! [`RuntimeBridge::start_app`] and [`RuntimeBridge::stop_app`]; they only
//! enqueue bounded commands and never call or await the runtime or Lua on the
//! Rune UI thread. [`ShellState::start_run`], [`ShellState::steer_run`] and
//! [`ShellState::cancel_run`] (with [`ShellController`] counterparts) expose the
//! same non-blocking path for host-started runs, and the host-owned run strip
//! renders the presented [`RunPresentation`] with bounded events, stream text,
//! lag/closed indication and command/steer/cancel controls.
//!
//! [`RuneShell`] assembles the Rune [`App`] and the background [`RuntimeBridge`]
//! for both the desktop executable (`run` / `into_app`) and headless tests
//! (`headless_runtime`). The shell contains no app-specific business logic: it
//! knows only host chrome, launcher entries and opaque semantic slots.
//!
//! # Host run controls
//!
//! The trusted shell renders a host-owned run strip in the footer, outside
//! every semantic slot, keyed in the `freya-shell:` namespace. It shows the
//! active run identity, generic [`RunState`](freya_runtime::RunState), closed
//! marker and dropped-event count, bounded stream text and event views, and
//! provides host-owned command, steer and cancel controls with accessible
//! region, textbox and button roles and labels. The command and steer drafts
//! are bounded local `TextEdit` values capped at the host byte limits
//! ([`crate::MAX_RUN_COMMAND_NAME_BYTES`] and
//! [`crate::MAX_RUN_STEER_INPUT_BYTES`]) as the user types, rejecting oversize
//! input on a UTF-8 boundary. Drafts stay in the editor until the bridge
//! settles an accepted run start or steer receipt; rejected or failed commands
//! keep the typed draft for correction, and new typing after a submission is
//! preserved when the accepted prefix is removed. Run replacement and stop
//! still clear the drafts. Empty or oversized drafts are rejected locally.
//! Every control only enqueues a bounded bridge command and never calls or
//! awaits the runtime or Lua on the UI thread; cancel is a safe no-op while
//! idle.
//!
//! # State, ownership and threading
//!
//! [`ShellState`] is owned by the Rune UI thread and implements [`BridgeUiState`]
//! and [`PresentationStateHost`]. The bridge command thread holds only the
//! thread-safe `AppHandle<ShellState>` and applies updates through
//! `AppHandle::update_if`; the closure mutates only the cached
//! [`BridgePresentation`], which reconciles its [`PresentationState`] with the
//! accepted snapshot and triggers a Rune re-render on the next frame. The view
//! function reads only cached owned state plus the cloneable bounded
//! [`UiActionQueue`] and never calls or awaits the runtime or Lua.
//!
//! [`RuneShell`], [`ShellState`] and [`ShellController`] contain `Rc`,
//! `RefCell`/`OnceCell` and Rune element state, so they stay on the UI thread and
//! are not `Send`. Mapped package elements capture `Rc<UiActionQueue>` handlers,
//! so interactive nodes enqueue [`UiActionRequest`](freya_runtime::UiActionRequest)
//! values into the bounded queue without blocking. [`ShellController::shutdown`]
//! joins the bridge command thread and must only be used during teardown, not
//! from a view or event handler.
//!
//! # Controlled input, focus and transient controls
//!
//! [`ShellState::presentation_state`] exposes the local [`PresentationState`]
//! reconciled from every accepted snapshot. `text_input` nodes map to Rune's
//! real text editor bound to that state's long-lived `TextEdit` values, so local
//! edits update draft, caret, selection and IME composition on the UI thread
//! without dispatching per keystroke; Return submits the current draft through
//! the bounded action queue. Stable contribution-scoped node keys let Rune's
//! retained tree preserve keyboard focus, caret and scroll offsets across
//! snapshot refreshes without remounting editors. Reconciliation drops the
//! local state of nodes and contributions that vanished, so a later reload of
//! the same key starts a fresh editor instead of resurrecting a stale draft, and
//! a removed focused editor blurs on the UI update path. Controlled selects
//! own a local popup/listbox with accessible option roles, pointer and keyboard
//! selection, Escape/outside-click dismissal and committed snapshot selection.
//! Primary buttons that declare `draft_input` submit the current editor draft;
//! the draft clears only when an accepted snapshot settles the action. Checkbox
//! presses keep a transient optimistic checked value until the snapshot
//! revision or a bridge diagnostic supersedes it, and every interactive node
//! validates its captured action token against the current snapshot revision
//! and claims one action per press to avoid stale-token use and duplicate
//! dispatch. The host approval dialog is a Rune modal trap with background
//! inertness, modal accessibility state, initial focus on its primary action
//! button, an explicit approve/deny/cancel decision, and a per-token pending
//! resolution guard that disables duplicate presses until the pending snapshot
//! advances or an interaction diagnostic clears it.

pub(crate) mod composition;
#[cfg(test)]
mod tests;

use std::cell::{OnceCell, RefCell};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use freya_runtime::{
    AppInstanceId, ApprovalDecision, HostValue, InteractionToken, LuaPackage, PendingInteraction,
    RunId, RuntimeHandle,
};
use rune::{App, AppHandle, AppSpec, ColorScheme, Cx, El, Env, Runtime as RuneRuntime, TextEdit};

use crate::bridge::{
    BridgeConfig, BridgeDiagnostic, BridgeDriver, BridgePresentation, BridgeStartError,
    BridgeStatus, BridgeSubmitError, BridgeUiState, RuntimeBridge, UiActionQueue,
};
use crate::presentation::{PresentationState, PresentationStateHost, UiAppearance};
use crate::run::{
    validate_run_command, validate_run_input, RunPresentation, MAX_RUN_STEER_INPUT_BYTES,
};

/// Host-owned window and launcher configuration for [`RuneShell`].
#[derive(Clone, Debug)]
pub struct ShellConfig {
    title: String,
    size: (f32, f32),
    min_size: Option<(f32, f32)>,
    appearance: UiAppearance,
    apps: Vec<ShellApp>,
}

impl ShellConfig {
    /// Creates a shell configuration with a host window title and logical size.
    pub fn new(title: impl Into<String>, size: (f32, f32)) -> Self {
        Self {
            title: title.into(),
            size,
            min_size: None,
            appearance: UiAppearance::default(),
            apps: Vec::new(),
        }
    }

    /// Sets the minimum window size the host allows.
    pub fn with_min_size(mut self, min_size: (f32, f32)) -> Self {
        self.min_size = Some(min_size);
        self
    }

    /// Selects the initial host appearance.
    pub fn with_appearance(mut self, appearance: UiAppearance) -> Self {
        self.appearance = appearance;
        self
    }

    /// Adds one host-owned launcher entry.
    pub fn with_app(mut self, app: ShellApp) -> Self {
        self.apps.push(app);
        self
    }

    /// Returns the host window title.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Returns the logical window size.
    pub const fn size(&self) -> (f32, f32) {
        self.size
    }

    /// Returns the minimum window size, when configured.
    pub const fn min_size(&self) -> Option<(f32, f32)> {
        self.min_size
    }

    /// Returns the initial host appearance.
    pub const fn appearance(&self) -> UiAppearance {
        self.appearance
    }

    /// Returns the host launcher entries in display order.
    pub fn apps(&self) -> &[ShellApp] {
        &self.apps
    }
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self::new("Freya", (1024.0, 680.0))
    }
}

/// One host-owned launcher entry for an app package and its private plugins.
#[derive(Clone, Debug)]
pub struct ShellApp {
    title: String,
    package: LuaPackage,
    plugins: Vec<LuaPackage>,
}

impl ShellApp {
    /// Creates a launcher entry for an app package with no private plugins.
    pub fn new(title: impl Into<String>, package: LuaPackage) -> Self {
        Self {
            title: title.into(),
            package,
            plugins: Vec::new(),
        }
    }

    /// Adds one private plugin package launched beside the app.
    pub fn with_plugin(mut self, plugin: LuaPackage) -> Self {
        self.plugins.push(plugin);
        self
    }

    /// Replaces the private plugin packages launched beside the app.
    pub fn with_plugins(mut self, plugins: impl IntoIterator<Item = LuaPackage>) -> Self {
        self.plugins = plugins.into_iter().collect();
        self
    }

    /// Returns the launcher label shown in host chrome.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Returns the app package launched by this entry.
    pub fn package(&self) -> &LuaPackage {
        &self.package
    }

    /// Returns the package identity string used for host keys and navigation.
    pub fn package_id(&self) -> &str {
        self.package.id().as_str()
    }

    /// Returns the private plugin packages in launch order.
    pub fn plugins(&self) -> &[LuaPackage] {
        &self.plugins
    }
}

/// Why a host shell launch, run or stop request was not submitted to the runtime bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellRequestError {
    /// The launcher has no entry at the requested index.
    UnknownApp(usize),
    /// The shell has no attached bridge controller or active target for the
    /// request.
    Unavailable,
    /// A run command name, run input or steer draft was empty or exceeded the
    /// bounded host run limits.
    InvalidRunRequest,
    /// The bounded bridge queue rejected the non-blocking submission.
    Submit(BridgeSubmitError),
}

impl fmt::Display for ShellRequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownApp(index) => {
                write!(formatter, "launcher entry {index} does not exist")
            }
            Self::Unavailable => formatter.write_str("the shell controller is unavailable"),
            Self::InvalidRunRequest => formatter.write_str(
                "the run command, run input or steer draft is empty or exceeds the bounded limit",
            ),
            Self::Submit(error) => write!(formatter, "bridge submission failed: {error}"),
        }
    }
}

impl std::error::Error for ShellRequestError {}

/// Non-blocking command entry points over one [`RuntimeBridge`].
///
/// The controller is shared on the Rune UI thread through `Rc`. Its methods only
/// try-send onto the bridge's bounded queues and never call or await the runtime
/// or Lua. [`ShellController::shutdown`] joins the background thread and belongs
/// to teardown, never to a view or event handler.
pub struct ShellController {
    bridge: RefCell<Option<RuntimeBridge>>,
    actions: Rc<UiActionQueue>,
}

impl ShellController {
    fn new(bridge: RuntimeBridge) -> Rc<Self> {
        let actions = Rc::new(bridge.action_queue());
        Rc::new(Self {
            bridge: RefCell::new(Some(bridge)),
            actions,
        })
    }

    /// Submits a non-blocking start command for one app and its private plugins.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the bounded command queue is
    /// full and [`BridgeSubmitError::Closed`] when the bridge has shut down.
    pub fn start_app(
        &self,
        app: LuaPackage,
        plugins: Vec<LuaPackage>,
    ) -> Result<(), BridgeSubmitError> {
        let bridge = self.bridge.borrow();
        match bridge.as_ref() {
            Some(bridge) => bridge.start_app(app, plugins),
            None => Err(BridgeSubmitError::Closed),
        }
    }

    /// Submits a non-blocking command to stop the current app instance.
    ///
    /// Stopping an idle bridge is a no-op enforced by the bridge.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the bounded command queue is
    /// full and [`BridgeSubmitError::Closed`] when the bridge has shut down.
    pub fn stop_app(&self) -> Result<(), BridgeSubmitError> {
        let bridge = self.bridge.borrow();
        match bridge.as_ref() {
            Some(bridge) => bridge.stop_app(),
            None => Err(BridgeSubmitError::Closed),
        }
    }

    /// Submits a non-blocking command resolving one pending interaction for
    /// `instance` with an opaque token and closed decision.
    ///
    /// The UI thread only enqueues this bounded command; the bridge command
    /// thread forwards it to `RuntimeHandle::resolve_interaction`.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the bounded command queue is
    /// full and [`BridgeSubmitError::Closed`] when the bridge has shut down.
    pub fn resolve_interaction(
        &self,
        instance: AppInstanceId,
        token: InteractionToken,
        decision: ApprovalDecision,
    ) -> Result<(), BridgeSubmitError> {
        let bridge = self.bridge.borrow();
        match bridge.as_ref() {
            Some(bridge) => bridge.resolve_interaction(instance, token, decision),
            None => Err(BridgeSubmitError::Closed),
        }
    }

    /// Submits a non-blocking start command for one app-command run on
    /// `instance`.
    ///
    /// The bridge command thread fences `instance` against the active
    /// instance and validates the bounded command and input before calling the
    /// driver.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the bounded command queue is
    /// full and [`BridgeSubmitError::Closed`] when the bridge has shut down.
    pub fn start_run(
        &self,
        instance: AppInstanceId,
        command: String,
        input: HostValue,
    ) -> Result<(), BridgeSubmitError> {
        let bridge = self.bridge.borrow();
        match bridge.as_ref() {
            Some(bridge) => bridge.start_run(instance, command, input),
            None => Err(BridgeSubmitError::Closed),
        }
    }

    /// Submits a non-blocking command queueing steer `input` for one run.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the bounded command queue is
    /// full and [`BridgeSubmitError::Closed`] when the bridge has shut down.
    pub fn steer_run(
        &self,
        instance: AppInstanceId,
        run: RunId,
        input: HostValue,
    ) -> Result<(), BridgeSubmitError> {
        let bridge = self.bridge.borrow();
        match bridge.as_ref() {
            Some(bridge) => bridge.steer_run(instance, run, input),
            None => Err(BridgeSubmitError::Closed),
        }
    }

    /// Submits a non-blocking command cancelling one run.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeSubmitError::Full`] when the bounded command queue is
    /// full and [`BridgeSubmitError::Closed`] when the bridge has shut down.
    pub fn cancel_run(&self, instance: AppInstanceId, run: RunId) -> Result<(), BridgeSubmitError> {
        let bridge = self.bridge.borrow();
        match bridge.as_ref() {
            Some(bridge) => bridge.cancel_run(instance, run),
            None => Err(BridgeSubmitError::Closed),
        }
    }

    /// Returns a clone of the bounded UI action queue.
    pub fn action_queue(&self) -> UiActionQueue {
        (*self.actions).clone()
    }

    /// Shuts down the background bridge and joins its command thread.
    ///
    /// This abandons pending runtime work, clears the presentation cache and
    /// closes both bounded queues. It must be called from teardown, never from
    /// a Rune view or event handler.
    pub fn shutdown(&self) {
        let bridge = { self.bridge.borrow_mut().take() };
        drop(bridge);
    }

    pub(crate) fn action_sink(&self) -> &Rc<UiActionQueue> {
        &self.actions
    }
}

/// Rune UI state owned by the trusted shell.
///
/// The state carries the host configuration, current appearance, cached
/// [`BridgePresentation`] and the shared [`ShellController`]. It implements
/// [`BridgeUiState`] so the bridge applies updates only to the cached
/// presentation on the Rune UI thread.
pub struct ShellState {
    config: ShellConfig,
    appearance: UiAppearance,
    presentation: BridgePresentation,
    controller: Rc<OnceCell<Rc<ShellController>>>,
}

impl ShellState {
    fn new(config: ShellConfig, controller: Rc<OnceCell<Rc<ShellController>>>) -> Self {
        let appearance = config.appearance();
        Self {
            config,
            appearance,
            presentation: BridgePresentation::default(),
            controller,
        }
    }

    /// Returns the host window title.
    pub fn title(&self) -> &str {
        self.config.title()
    }

    /// Returns the configured logical window size.
    pub const fn size(&self) -> (f32, f32) {
        self.config.size()
    }

    /// Returns host launcher entries in display order.
    pub fn apps(&self) -> &[ShellApp] {
        self.config.apps()
    }

    /// Returns the active host appearance.
    pub const fn appearance(&self) -> UiAppearance {
        self.appearance
    }

    /// Updates the active host appearance.
    ///
    /// A Rune event handler that calls this re-renders the shell on the next
    /// commit; host code mutating state outside a handler should call
    /// `Runtime::invalidate` before the next frame. Native window chrome can be
    /// kept in sync through `Tx::set_color_scheme`.
    pub fn set_appearance(&mut self, appearance: UiAppearance) {
        self.appearance = appearance;
    }

    /// Toggles between light and dark appearance and returns the new value.
    pub fn toggle_appearance(&mut self) -> UiAppearance {
        self.appearance = match self.appearance {
            UiAppearance::Light => UiAppearance::Dark,
            UiAppearance::Dark => UiAppearance::Light,
        };
        self.appearance
    }

    /// Returns the cached presentation updated by the bridge on the UI thread.
    pub fn presentation(&self) -> &BridgePresentation {
        &self.presentation
    }

    /// Returns the cached bridge lifecycle status.
    pub fn status(&self) -> &BridgeStatus {
        self.presentation.status()
    }

    /// Returns the active app instance identity when the bridge status is running.
    pub fn active_instance(&self) -> Option<&AppInstanceId> {
        self.presentation.active_instance()
    }

    /// Returns the bounded cached bridge diagnostics, oldest first.
    pub fn diagnostics(&self) -> &[BridgeDiagnostic] {
        self.presentation.diagnostics()
    }

    /// Returns the pending interaction requests delivered for the active app
    /// instance, oldest first.
    pub fn pending_interactions(&self) -> &[PendingInteraction] {
        self.presentation.pending_interactions()
    }

    /// Returns the oldest pending interaction request shown as the host dialog.
    pub fn active_interaction(&self) -> Option<&PendingInteraction> {
        self.presentation.active_interaction()
    }

    /// Submits a non-blocking answer for one pending interaction request.
    ///
    /// The token must come from a delivered pending view; the runtime rejects
    /// forged, foreign, stale, revoked and already-answered tokens. The Rune
    /// UI thread only enqueues the bounded bridge command and never calls the
    /// runtime or Lua. A rapid duplicate press for the same token before the
    /// pending snapshot advances or an interaction diagnostic arrives is
    /// guarded locally and enqueues only one resolution.
    ///
    /// # Errors
    ///
    /// Returns [`ShellRequestError::Unavailable`] when no active instance or
    /// controller is attached, or [`ShellRequestError::Submit`] when the
    /// bounded bridge command queue is full or closed.
    pub fn resolve_interaction(
        &self,
        token: InteractionToken,
        decision: ApprovalDecision,
    ) -> Result<(), ShellRequestError> {
        let instance = self
            .presentation
            .active_instance()
            .cloned()
            .ok_or(ShellRequestError::Unavailable)?;
        let controller = self
            .controller
            .get()
            .ok_or(ShellRequestError::Unavailable)?;
        if !self.presentation.mark_interaction_resolution_pending(token) {
            return Ok(());
        }
        match controller.resolve_interaction(instance, token, decision) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.presentation.release_interaction_resolution(token);
                Err(ShellRequestError::Submit(error))
            }
        }
    }

    /// Submits a non-blocking start for the launcher entry at `index`.
    ///
    /// # Errors
    ///
    /// Returns [`ShellRequestError::UnknownApp`] when no launcher entry exists
    /// at `index`, [`ShellRequestError::Unavailable`] when no controller is
    /// attached, or [`ShellRequestError::Submit`] when the bounded bridge queue
    /// is full or closed.
    pub fn launch_app(&self, index: usize) -> Result<(), ShellRequestError> {
        let app = self
            .config
            .apps()
            .get(index)
            .ok_or(ShellRequestError::UnknownApp(index))?;
        let controller = self
            .controller
            .get()
            .ok_or(ShellRequestError::Unavailable)?;
        controller
            .start_app(app.package().clone(), app.plugins().to_vec())
            .map_err(ShellRequestError::Submit)
    }

    /// Submits a non-blocking stop command for the current app instance.
    ///
    /// # Errors
    ///
    /// Returns [`ShellRequestError::Unavailable`] when no controller is
    /// attached or [`ShellRequestError::Submit`] when the bounded bridge queue
    /// is full or closed.
    pub fn stop_app(&self) -> Result<(), ShellRequestError> {
        let controller = self
            .controller
            .get()
            .ok_or(ShellRequestError::Unavailable)?;
        controller.stop_app().map_err(ShellRequestError::Submit)
    }

    /// Returns the shared non-blocking controller when it is attached.
    pub fn controller(&self) -> Option<Rc<ShellController>> {
        self.controller.get().cloned()
    }

    /// Returns the presented run of the active app instance, when running.
    pub fn run(&self) -> Option<&RunPresentation> {
        self.presentation.run()
    }

    /// Returns the current host-owned run steer draft text.
    pub fn run_steer_draft(&self) -> &str {
        self.presentation.run_steer_draft_text()
    }

    /// Returns the current host-owned run command draft text.
    pub fn run_command_draft(&self) -> &str {
        self.presentation.run_command_draft_text()
    }

    /// Submits a non-blocking command starting one app command as a run on the
    /// active instance.
    ///
    /// The command name must be 1 to [`crate::MAX_RUN_COMMAND_NAME_BYTES`] UTF-8 bytes
    /// and `input` must satisfy the bounded host run input limits. The UI
    /// thread only validates and enqueues; the bridge command thread fences the
    /// active instance and calls the runtime.
    ///
    /// # Errors
    ///
    /// Returns [`ShellRequestError::Unavailable`] when no app instance is
    /// active or no controller is attached,
    /// [`ShellRequestError::InvalidRunRequest`] when the command or input is
    /// outside the host bounds, or [`ShellRequestError::Submit`] when the
    /// bounded bridge queue is full or closed.
    pub fn start_run(
        &self,
        command: impl Into<String>,
        input: HostValue,
    ) -> Result<(), ShellRequestError> {
        let instance = self
            .presentation
            .active_instance()
            .cloned()
            .ok_or(ShellRequestError::Unavailable)?;
        let controller = self
            .controller
            .get()
            .ok_or(ShellRequestError::Unavailable)?;
        let command = command.into();
        if !validate_run_command(&command) || !validate_run_input(&input) {
            return Err(ShellRequestError::InvalidRunRequest);
        }
        controller
            .start_run(instance, command, input)
            .map_err(ShellRequestError::Submit)
    }

    /// Submits a non-blocking command queueing steer `input` for the active
    /// running run.
    ///
    /// # Errors
    ///
    /// Returns [`ShellRequestError::Unavailable`] when no active running run
    /// or controller is available, [`ShellRequestError::InvalidRunRequest`]
    /// when `input` exceeds the bounded host run input limits, or
    /// [`ShellRequestError::Submit`] when the bounded bridge queue is full or
    /// closed.
    pub fn steer_run(&self, input: HostValue) -> Result<(), ShellRequestError> {
        let instance = self
            .presentation
            .active_instance()
            .cloned()
            .ok_or(ShellRequestError::Unavailable)?;
        let run = self
            .presentation
            .run()
            .filter(|run| run.can_steer())
            .map(|run| run.run_id().clone())
            .ok_or(ShellRequestError::Unavailable)?;
        let controller = self
            .controller
            .get()
            .ok_or(ShellRequestError::Unavailable)?;
        if !validate_run_input(&input) {
            return Err(ShellRequestError::InvalidRunRequest);
        }
        controller
            .steer_run(instance, run, input)
            .map_err(ShellRequestError::Submit)
    }

    /// Submits a non-blocking command cancelling the active run.
    ///
    /// Cancelling while idle, after a run finished or without an attached
    /// controller is a safe no-op that returns `Ok(())` when idle and
    /// [`ShellRequestError::Unavailable`] only when no controller exists.
    ///
    /// # Errors
    ///
    /// Returns [`ShellRequestError::Submit`] when the bounded bridge queue is
    /// full or closed.
    pub fn cancel_run(&self) -> Result<(), ShellRequestError> {
        let controller = self
            .controller
            .get()
            .ok_or(ShellRequestError::Unavailable)?;
        let Some(instance) = self.presentation.active_instance().cloned() else {
            return Ok(());
        };
        let Some(run) = self
            .presentation
            .run()
            .filter(|run| run.can_cancel())
            .map(|run| run.run_id().clone())
        else {
            return Ok(());
        };
        controller
            .cancel_run(instance, run)
            .map_err(ShellRequestError::Submit)
    }

    /// Validates and submits the host steer input draft.
    ///
    /// The draft stays in the editor until the bridge forwards an accepted
    /// steer receipt; a rejected or failed submit keeps the typed draft so it
    /// can be corrected and retried.
    pub(crate) fn submit_run_steer(&mut self) -> Result<(), ShellRequestError> {
        let draft = self.presentation.run_steer_draft_text().to_owned();
        if draft.is_empty() || draft.len() > MAX_RUN_STEER_INPUT_BYTES {
            return Err(ShellRequestError::InvalidRunRequest);
        }
        self.steer_run(HostValue::String(draft.clone()))?;
        self.presentation.mark_run_steer_submitted(draft);
        Ok(())
    }

    /// Validates and submits the host run command draft with `HostValue::Null`
    /// input.
    ///
    /// The draft stays in the editor until the accepted run presentation
    /// arrives; a rejected or failed start keeps the typed command.
    pub(crate) fn submit_run_command(&mut self) -> Result<(), ShellRequestError> {
        let draft = self.presentation.run_command_draft_text().to_owned();
        let command = draft.trim().to_owned();
        if !validate_run_command(&command) {
            return Err(ShellRequestError::InvalidRunRequest);
        }
        self.start_run(command, HostValue::Null)?;
        self.presentation.mark_run_command_submitted(draft);
        Ok(())
    }

    pub(crate) fn run_steer_edit_mut(&mut self) -> &mut TextEdit {
        self.presentation.run_steer_draft_mut()
    }

    pub(crate) fn run_command_edit_mut(&mut self) -> &mut TextEdit {
        self.presentation.run_command_draft_mut()
    }

    /// Returns the local presentation state reconciled with the cached snapshot.
    ///
    /// The state holds controlled text input drafts, caret, selection, IME
    /// composition and per-node interaction guards keyed by contribution-scoped
    /// node keys. It is owned by the Rune UI thread and carries no runtime,
    /// Lua, plugin or window authority.
    pub fn presentation_state(&self) -> &PresentationState {
        self.presentation.presentation_state()
    }
}

impl BridgeUiState for ShellState {
    fn bridge_presentation_mut(&mut self) -> &mut BridgePresentation {
        &mut self.presentation
    }
}

impl PresentationStateHost for ShellState {
    fn presentation_state(&self) -> &PresentationState {
        ShellState::presentation_state(self)
    }

    fn presentation_state_mut(&mut self) -> &mut PresentationState {
        self.presentation.presentation_state_mut()
    }
}

/// Composition root for the trusted Rune desktop shell.
///
/// [`RuneShell`] owns the Rune [`App`] with host window configuration and the
/// shared [`ShellController`] over one background [`RuntimeBridge`]. Desktop
/// composition roots can call [`RuneShell::run`] or customize the Rune app via
/// [`RuneShell::into_app`]; headless tests use
/// [`RuneShell::headless_runtime`].
pub struct RuneShell {
    app: App<ShellState>,
    controller: Rc<ShellController>,
    size: (f32, f32),
}

impl RuneShell {
    /// Builds the shell app and background bridge against a real runtime handle.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeStartError`] when the bridge command thread cannot be
    /// spawned.
    pub fn new(
        runtime: RuntimeHandle,
        config: ShellConfig,
        bridge: BridgeConfig,
    ) -> Result<Self, BridgeStartError> {
        Self::assemble(config, bridge, |handle, bridge_config| {
            RuntimeBridge::new(handle, runtime, bridge_config)
        })
    }

    /// Builds the shell app and background bridge against an explicit driver.
    ///
    /// This is the seam for deterministic adapter tests and replaceable runtime
    /// drivers; production composition roots use [`RuneShell::new`].
    ///
    /// # Errors
    ///
    /// Returns [`BridgeStartError`] when the bridge command thread cannot be
    /// spawned.
    pub fn with_driver(
        driver: Arc<dyn BridgeDriver>,
        config: ShellConfig,
        bridge: BridgeConfig,
    ) -> Result<Self, BridgeStartError> {
        Self::assemble(config, bridge, |handle, bridge_config| {
            RuntimeBridge::with_driver(handle, driver, bridge_config)
        })
    }

    fn assemble(
        config: ShellConfig,
        bridge_config: BridgeConfig,
        start_bridge: impl FnOnce(
            AppHandle<ShellState>,
            BridgeConfig,
        ) -> Result<RuntimeBridge, BridgeStartError>,
    ) -> Result<Self, BridgeStartError> {
        let controller_slot = Rc::new(OnceCell::new());
        let state = ShellState::new(config.clone(), Rc::clone(&controller_slot));
        let mut spec = AppSpec::without_init(config.title().to_owned(), config.size(), shell_view);
        spec.min_size = config.min_size();
        let app = App::new(spec)
            .with_state(state)
            .color_scheme(appearance_color_scheme(config.appearance()));
        let handle = app.handle();
        let bridge = start_bridge(handle, bridge_config)?;
        let controller = ShellController::new(bridge);
        let _previous = controller_slot.set(Rc::clone(&controller));
        Ok(Self {
            app,
            controller,
            size: config.size(),
        })
    }

    /// Returns the shared non-blocking command controller.
    pub fn controller(&self) -> Rc<ShellController> {
        Rc::clone(&self.controller)
    }

    /// Returns the configured logical window size.
    pub const fn size(&self) -> (f32, f32) {
        self.size
    }

    /// Consumes the shell and returns the configured Rune [`App`].
    ///
    /// Desktop runners can add Rune window or app options before calling
    /// [`App::run`]; the shell state keeps its controller alive.
    pub fn into_app(self) -> App<ShellState> {
        self.app
    }

    /// Runs the desktop shell event loop until the app quits.
    pub fn run(self) {
        self.app.run();
    }

    /// Builds a headless Rune runtime configured with the shell state and view.
    pub fn headless_runtime(self, env: Env) -> RuneRuntime<ShellState> {
        self.app.headless_runtime(self.size, env)
    }

    /// Shuts down the background bridge and joins its command thread.
    ///
    /// Call from teardown only, never from a Rune view or event handler.
    pub fn shutdown(&self) {
        self.controller.shutdown();
    }
}

fn shell_view(state: &ShellState, _cx: &mut Cx<ShellState>) -> El {
    composition::compose_shell(state)
}

fn appearance_color_scheme(appearance: UiAppearance) -> ColorScheme {
    match appearance {
        UiAppearance::Light => ColorScheme::Light,
        UiAppearance::Dark => ColorScheme::Dark,
    }
}
