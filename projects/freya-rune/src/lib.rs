//! Rune desktop presentation adapter for Freya.
//!
//! This crate pins the `anomalyco/rune` git revision and depends on
//! `freya-runtime` and `freya-capabilities`. It currently provides four layers:
//!
//! - The pure presentation mapping layer: [`map_snapshot`] and [`map_view`] turn
//!   validated, read-only `ui/v1` snapshots and view trees into mapped Rune
//!   [`El`](rune::El) trees with scoped stable keys, semantic accessibility
//!   roles and labels, closed style token mappings and non-blocking action
//!   handlers wired to a caller-owned [`UiActionSink`].
//! - The background runtime bridge: [`RuntimeBridge`] owns one dedicated
//!   `std::thread` that drives async `RuntimeHandle` operations with a small
//!   thread-waker executor, watches the active instance for snapshot revisions,
//!   delivers coalesced snapshots to the Rune UI thread through
//!   [`AppHandle::update_if`](rune::AppHandle::update_if) and drains a bounded
//!   action queue sequentially into `RuntimeHandle::dispatch_ui_action`. The
//!   UI thread only reads cached [`BridgePresentation`] state and never awaits
//!   the runtime or calls Lua. The bridge also carries bounded non-blocking
//!   run start, steer and cancel commands, owns the active run's completion
//!   future and cursor-based event waits on the command thread, and presents a
//!   bounded [`RunPresentation`] (run id, generic run state, ordered transient
//!   event views, bounded stream text, lag count, closed flag and last steer
//!   receipt) with stale-target fencing and cleanup on stop, replacement and
//!   shutdown. Queued action requests are stamped with the
//!   snapshot instance and revision current at submission and discarded when a
//!   newer snapshot, contribution removal, stop or queue clear makes that scope
//!   stale; stale or revoked in-flight tokens surface as bounded diagnostics
//!   without executing Lua or resurrecting removed views.
//!
//! - The trusted host-owned Rune shell: [`RuneShell`] configures the host window,
//!   composes deterministic slot layout for `main`, `sidebar`, `panel` and
//!   `status`, routes non-blocking launch and stop entry points through the
//!   bridge, and owns appearance selection and host chrome. It provides a
//!   library API for a desktop executable and headless tests without app-specific
//!   semantics. When a previously rendered contribution disappears from a newer
//!   snapshot the shell keeps its slot layout with one host-owned
//!   [`ContributionPlaceholder`] near the removed view's former position, with
//!   no stale tree, title, label, key or action handler; reloading the same
//!   contribution id replaces the placeholder with the new tree, while empty
//!   snapshots and stopped instances return to host slot placeholders.
//! - The desktop composition root: [`desktop`] wires the `freya` executable
//!   around repository package discovery, manifest config schemas, an optional
//!   `profile/v1` profile document, the `freya-capabilities` provider catalog, a
//!   `freya-runtime` runtime, [`RuneShell`] and the embedded built-in Lua demo
//!   fallback. Discovered app bundles populate host launcher entries and the
//!   resolved profile default app bundle is launched through the bounded shell
//!   bridge; unknown, non-app or broken default apps and invalid package roots
//!   or bundles fail startup with a structured error, while no packaged app
//!   keeps the built-in demo fallback. A resolved provider/model selection is
//!   routed through the catalog into `Runtime::new`; with no selection the
//!   documented provider-less fallback applies, and unresolved selections fail
//!   startup with a structured error. The discovered catalog, bundles and
//!   resolved profile are exposed as owned data; desktop package installer UI
//!   and local plugin store composition, a Rune hot reload UI, a skill runtime
//!   and a network provider driver remain later milestones.
//!
//! Controlled input uses [`map_snapshot_with_state`] and
//! [`map_view_with_state`] with an app state implementing
//! [`PresentationStateHost`]. [`PresentationState`] holds UI-thread-only editors,
//! caret/selection, IME composition and interaction guards keyed by
//! contribution-scoped node keys; stable keys preserve Rune-retained focus and
//! scroll offsets across snapshot refreshes. Reconciliation drops the local
//! state of removed nodes and contributions, so a disabled or reloaded editor
//! starts fresh instead of resurrecting a stale draft, and a removed focused
//! editor is blurred on the UI update path. Mapping and shell rendering never
//! execute Lua, call the runtime, block or touch a GPU.

mod bridge;
pub mod desktop;
mod presentation;
mod run;
mod shell;

pub use bridge::{
    BridgeConfig, BridgeDiagnostic, BridgeDiagnosticKind, BridgeDriver, BridgeFuture,
    BridgePresentation, BridgeStartError, BridgeStartedRun, BridgeStatus, BridgeSubmitError,
    BridgeUiState, ContributionPlaceholder, RuntimeBridge, UiActionQueue,
};
pub use presentation::{
    map_snapshot, map_snapshot_with_state, map_view, map_view_with_state, scoped_node_key,
    MappedSnapshot, MappedView, PresentationState, PresentationStateHost, TextInputState,
    UiActionSink, UiAppearance, MAX_CONTROLLED_TEXT_INPUT_BYTES,
};
pub use run::{
    RunEventView, RunEventViewKind, RunPresentation, MAX_RUN_COMMAND_NAME_BYTES,
    MAX_RUN_EVENT_PREVIEW_BYTES, MAX_RUN_INPUT_DEPTH, MAX_RUN_INPUT_ITEMS,
    MAX_RUN_INPUT_STRING_BYTES, MAX_RUN_PRESENTED_EVENTS, MAX_RUN_STEER_INPUT_BYTES,
    MAX_RUN_STREAM_TEXT_BYTES,
};
pub use shell::{RuneShell, ShellApp, ShellConfig, ShellController, ShellRequestError, ShellState};
