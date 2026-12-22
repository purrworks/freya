//! Application and run supervision for Freya hosts.
//!
//! The runtime owns app instances, runs and the composition root that binds
//! the kernel, the Lua execution engine and purr-kit. It maps raw Lua
//! registrations into kernel plugins, services, events and purr-kit tools. It
//! is UI-independent: Rune, DOM, GPU and window types do not belong here.
//!
//! The implemented vertical slice starts an app package and ordered private
//! plugin packages in their own kernel scope, runs Lua commands with a
//! [`CallContext`], dispatches model and tool calls through purr-kit, publishes
//! live run events and removes every registration when an instance stops. Lua
//! realms default to [`RealmTrustMode::AppManaged`]: an explicit Rust-only
//! [`LuaPackage::with_trust_mode`] designation may start a
//! [`RealmTrustMode::HostTrusted`] realm through [`LuaPluginFactory`], while
//! [`RuntimeHandle::start_app`] rejects any non-App-Managed app assembly and
//! preserves the App Managed default. The versioned `ui/v1` protocol DTOs, node
//! trees, snapshots, opaque action tokens
//! and limits are defined in the [`ui`] module, and [`UiTree::from_host_value`]
//! converts and validates a Lua [`HostValue`] tree fail-closed against those
//! limits, including the whole-tree retained text byte budget. Bounded local UI
//! image assets are registered by the host through
//! [`RuntimeHandle::register_local_ui_asset`] and resolved for Lua through the
//! capability-checked `freya.ui.asset` seam; validated image nodes carry owned
//! bounded [`UiAsset`] pixels inside committed snapshots. Each app instance owns one runtime UI coordinator over a
//! [`UiRenderScheduler`] and [`UiActionBindings`] table: committed Lua views
//! from the app package and its private plugins are authorized by package role
//! slot policy, rendered on their realm owner thread, validated into committed
//! snapshots in deterministic contribution id order and re-rendered after
//! `freya.ui.invalidate` or an authorized action. Tokens bind instance, scope,
//! plugin generation, view, action and the exact snapshot revision; old,
//! revoked, unloaded and stopped tokens are rejected. [`RuntimeHandle::ui_snapshot`]
//! returns an owned snapshot, [`RuntimeHandle::wait_ui_snapshot`] parks without
//! polling until the revision changes or the instance stops, and
//! [`RuntimeHandle::dispatch_ui_action`] authorizes an opaque token and validates
//! the action payload iteratively against the runtime value limits before
//! invoking the owning package's Lua action on its realm owner thread and
//! re-rendering the affected view; invalid payloads are rejected with
//! [`RuntimeErrorCode::UiActionRejected`] without running Lua. The versioned `run/v1` interaction protocol
//! DTOs, generic run states, steer requests and receipts with per-run input
//! sequences, and transient run events with per-run event sequences are
//! defined in the [`run_protocol`] module. Each active run owns a bounded FIFO
//! steer input queue: [`RuntimeHandle::steer_run`] validates and queues input,
//! assigning monotonic per-run sequences, and rejections use
//! [`RuntimeErrorCode::RunInputRejected`].
//! [`RuntimeHandle::take_run_input`] and
//! [`RuntimeHandle::take_run_input_for_context`] dequeue queued input with
//! instance, run and plugin ownership checks. Cancellation, completion and
//! instance stop remove the run queue and drop pending input. Each active run
//! also owns a bounded transient event stream with per-run monotonic
//! [`RunEventSequence`] numbers: starting a run records `State(Running)` first,
//! lifecycle transitions record `Cancelling` and the terminal state closes the
//! stream, and generic chunk/tool-progress events are published through
//! [`RuntimeHandle::emit_run_event`]. [`RuntimeHandle::subscribe_run_events`]
//! returns a cursor-based [`RunEventSubscription`] that replays bounded
//! history and live events without per-subscriber queues, reports explicit
//! [`RunEventStreamOutcome::Lagged`] when a slow subscriber falls behind, wakes
//! without polling and closes after the terminal event. Run events are
//! transient and never durable EventLog facts. Model calls made inside an
//! active run stream provider events into that run as bounded transient
//! `StreamChunk` events using the closed [`ModelStreamLabel`] vocabulary
//! while returning the same complete [`HostLlmResponse`] as a non-streaming
//! call; calls outside an active run keep using non-streaming generation.
//! The immutable `freya.run` Lua module exposes the Rust-attached run identity
//! and non-blocking `take_input` steer consumption through
//! `HostDispatcher::take_run_input` wired to
//! `RuntimeHandle::take_run_input_for_context`; Lua `RunEvent`
//! consumption/emission, a Lua start-run API, the Lua model streaming SDK and
//! tool streaming integration remain later milestones, while the built-in
//! `bundles/default-loop` Lua plugin package implements the default
//! agent loop over the generic `freya.prompt.collect`, `freya.hooks.invoke`,
//! `freya.services.call`, model, tool, steer and approval seams. The versioned
//! `interaction/v1` generic interaction request and approval primitive in the
//! [`interaction`] module is wired into each app instance: a live caller
//! binding registers a bounded pending request, frontends list owned
//! [`PendingInteraction`] views carrying an opaque [`InteractionToken`],
//! [`RuntimeHandle::resolve_interaction`] records one decision after
//! revalidating the live instance, plugin generation and run binding, and run,
//! plugin activation and instance lifecycle edges revoke pending requests and
//! wake waiters with `INTERACTION_CANCELLED`. The Lua approval SDK and the Rune
//! trusted-shell modal approval dialog consume this primitive; guarded tool
//! approval policy remains a later milestone. The
//! versioned `capability/v1` capability request and grant vocabulary and the
//! runtime-owned [`HostCapabilityBroker`] are implemented in the [`capability`]
//! module: declared requests never grant authority, only host-approved grants
//! bound to a live app, instance, plugin and activation are effective, and
//! checks fail closed with stable denial codes. The runtime owns one broker and
//! consults it from the guarded tool dispatcher for `CapabilityRequest::ToolCall`
//! before any Lua callback runs; the same dispatcher verifies the requested
//! tool is active in the instance registry and validates its argument object
//! against the tool's declared `input_schema` using a closed fail-closed JSON
//! Schema subset. Parsed manifest capability declarations bind to the live
//! activation subject as requests during activation and never grant authority
//! without host approval. The runtime also wires app-private storage through
//! [`Runtime::with_storage_backend`] and
//! [`Runtime::without_provider_with_storage_backend`]: every `freya.storage`
//! call checks the exact host-approved `CapabilityRequest::Storage(scope)`
//! grant, reuses or issues a host-only `StorageAccess`, maps backend failures to
//! structured `STORAGE_UNAVAILABLE`/`STORAGE_REJECTED`/`STORAGE_FAILED` errors
//! without exposing paths, roots or tokens to Lua, and revokes issued accesses
//! on plugin unload/reload, activation rollback, instance stop/abort or dropped
//! start, host capability revocation and runtime drop. Instance stop calls the
//! backend `stop_instance` to clear ephemeral storage while preserving
//! app-persistent data. The runtime wires the replaceable network and process
//! adapters through [`Runtime::with_network_backend`],
//! [`Runtime::with_process_backend`] and the combined
//! [`Runtime::with_capability_backends`] (with provider-less forms): every
//! `freya.network` request checks the exact host-approved
//! `CapabilityRequest::Network(host)` grant, issues or reuses a host-scoped
//! access and drives the async backend `send` on the Tokio host executor;
//! every `freya.process` run checks `CapabilityRequest::Process`, validates
//! the closed request and issues or reuses an exact program-scoped access
//! before running the synchronous backend on the host executor's blocking
//! pool. Adapter failures map to structured
//! `NETWORK_*`/`PROCESS_*` diagnostics without forwarding transport, path,
//! environment, payload or output details, and unload, reload, activation
//! rollback, stop/abort or dropped start, host revocation and runtime drop
//! revoke accesses, cancel active calls and call backend revoke/stop hooks.
//! Host-only [`RuntimeHandle`] methods declare requests, approve grants,
//! inspect effective grants and revoke plugin or instance authority, and
//! plugin unload/reload, scope close, stop, abort and dropped start revoke
//! activation authority. Manifest parsing and entry path confinement are
//! implemented; model-call broker enforcement, the remaining guarded
//! dispatcher stages (guarded tool UI progress and approval policy), runtime
//! broker/Lua wiring for the sandbox capability adapter together with its Lua
//! SDK, runtime/Lua wiring for the implemented skill catalog and search
//! adapters (and their Lua SDKs), a real network transport driver and real
//! OS-specific process and sandbox enforcer backends remain later milestones.
//! The versioned
//! `eventlog/v1`
//! durable semantic event log schema and the `projection/v1` projection
//! snapshot, update and reconnect contracts are defined in the [`durable`]
//! module: a closed core semantic event vocabulary with bounded app-defined
//! payloads, per-stream non-zero sequences, opaque event identities,
//! projection cursors and checkpoints, ordered live update envelopes and
//! rebuild-from-log rules. The durable event log runtime service
//! ([`EventLogService`]) is implemented over a replaceable [`EventLogStore`]
//! boundary with a closed [`EventLogJsonCodec`], a file-backed append-only
//! [`FileEventLogStore`] with fail-closed restart recovery and a volatile
//! [`MemoryEventLogStore`]; the runtime owns one service and exposes
//! [`RuntimeHandle::append_event`] plus bounded cursor reads and stream
//! metadata to live-instance callers while persisted entries remain readable
//! after instance stop or runtime recreation over the same durable store.
//! The generic projection engine ([`ProjectionEngine`]) is implemented in
//! `durable` over that service: an app or plugin supplies a [`ProjectionSpec`],
//! a deterministic [`ProjectionReducer`] and [`ProjectionLimits`], and the
//! engine rebuilds bounded-page snapshots from the durable log, applies
//! ordered live deltas with per-stream deduplication and gap detection, and
//! answers reconnect handshakes from bounded retained history or a fresh
//! rebuild. Runtime persistence hooks record accepted steer inputs, run status
//! transitions, guarded tool call/result facts, accepted job lifecycle
//! transitions and committed package reload facts; app-specific projections,
//! live projection update transport and frontend reconnect UI remain later
//! milestones. The
//! versioned `manifest/v1` package manifest schema and `profile/v1` host
//! profile schema contracts are defined in the [`manifest`] and [`profile`]
//! modules: a package manifest declares bounded identity, closed kind (`app`,
//! `plugin`, `skill`), package version, host API version, `lua5.4` engine,
//! entry path shape, optional `ui/v1` protocol and slots, service names, a
//! `capability/v1` request declaration, instance and background execution
//! policy, metadata, public command/event/service metadata and a bounded app
//! config schema; a host profile carries bounded identity and display name,
//! optional generic provider/model references, an optional default app and
//! bounded app-scoped `HostValue` settings whose content and UI belong to the
//! owning Lua package. The strict manifest parser and entry path confinement
//! are implemented in `manifest`. The generic host profile configuration
//! engine is implemented in `profile`: `ProfileStore` validates, creates,
//! updates, removes, lists and selects profiles and app-scoped settings,
//! `AppConfigSchemas` validates settings against known manifest config
//! schemas, `ProfileDefaults` and `ResolvedProfile` define deterministic
//! defaults layering, and the `ProfileCodec`/`ProfileStorage` seam with a
//! closed JSON codec and atomic file-backed adapter handles persistence.
//! Package discovery, manifest binding and launchable bundle assembly are
//! implemented in the [`package`] module: `discover_packages` scans configured
//! package roots deterministically without executing package code, validates
//! `manifest/v1` manifests, confines entries to canonical package roots,
//! rejects symlink, stray-file, layout, duplicate and malformed package states
//! with closed `PACKAGE_*` codes and binds each manifest into a
//! [`LuaPackage`] with package-root module confinement, provided, required and
//! optional service names, metadata, UI declaration and config schema.
//! `DiscoveredPackages::assemble_bundle` builds a launchable [`AppBundle`]
//! containing exactly one `app` package and its transitive private plugin
//! packages in deterministic provider-before-dependent order, rejecting
//! missing or ambiguous providers, cross-app dependencies, skill providers and
//! dependency cycles; skill packages stay discoverable metadata only.
//! Profile values remain app data and never grant capabilities. Package
//! installation and a local package store are implemented in the same
//! [`package`] module: [`PackageStore`] validates bounded local package
//! directories (strict `app.toml` plus `.lua` entries, confined entry, no
//! symlinks/hidden/unsupported entries, Lua 5.4 syntax and file, directory,
//! byte, path and depth limits) without executing package code, stages them
//! in a hidden directory inside the canonical package root, revalidates and
//! commits them with a same-filesystem rename, applies the explicit
//! [`PackageReplacePolicy`] version ordering with atomic rollback, serializes
//! mutations and catalog reads per canonical root, and uninstalls only a
//! revalidated direct child package directory. [`LuaRocksAdapter`] composes
//! that path with an explicit host-approved [`LuaRocksRunner`] seam: the
//! runtime ships no default runner, network client or registry and fails
//! closed with `LUAROCKS_UNAVAILABLE` before staging when no runner is
//! configured; a runner materializes a normalized pure-Lua LuaRocks tree
//! (`app.toml`, confined `host/init.lua` and `lua/**/*.lua` mapped to
//! package-root module paths) that the runtime validates, maps through the
//! same atomic store path and rejects native modules, bytecode, rockspecs,
//! symlinks, path escapes and exceeded bounds. Runtime package hot reload is
//! implemented on [`RuntimeHandle`] through [`RuntimeHandle::reload_app`],
//! [`RuntimeHandle::reload_plugin`], [`RuntimeHandle::reload_discovered_package`]
//! and [`RuntimeHandle::reload_package_from_root`]: a host-only replacement
//! generation is validated against the mounted app or private plugin position,
//! kind, trust mode and dependency contract before the kernel prepares it while
//! the old generation serves; failed or invalid reloads keep the old generation
//! serving, committed reloads drain old runs/jobs/interactions/capabilities/UI
//! assets and modal cache state, and each committed reload records a bounded
//! `workflow_transition` fact on the `instance:packages` durable stream. Package
//! signing/verification, remote registry and network fetch drivers, module
//! metadata manifests, a skill runtime, host profile config UI, app-specific
//! settings UI, a Rune full app reload UI, per-module hot replacement and
//! durable app state projection/migration across reloads remain later
//! milestones. Frontend adapters consume these owned
//! snapshots. The versioned `job/v1` generic background job primitive in the
//! [`jobs`] module is implemented: opaque [`JobId`], closed [`JobState`],
//! bounded [`JobSpec`]/[`JobReceipt`]/[`JobRecord`]/[`JobSummary`]/[`JobFailure`]
//! DTOs, bounded per-instance capacity, concurrency and terminal retention
//! ([`JobLimits`], [`Runtime::with_job_limits`]), host `RuntimeHandle` job
//! APIs, the immutable Lua `freya.jobs` SDK and durable `job:<n>`
//! `workflow_transition` lifecycle facts in the runtime event log service.
//! Submission is non-blocking, work runs on the host executor or owning realm
//! owner thread with failure/panic isolation, cancellation is prompt and
//! idempotent, plugin unload/reload generation changes and instance or
//! runtime lifecycle edges revoke jobs and wake waiters with `JOB_CANCELLED`,
//! and dropping a handle or wait future only stops observing. A Rune job UI
//! remains a later milestone. Subagent orchestration belongs to a Lua plugin
//! or package rather than the runtime core. The runtime owns one bounded
//! in-memory structured log sink for `freya.log` diagnostics: accepted calls
//! become owned [`RuntimeLogRecord`] values with a monotonic never-reused
//! sequence, closed [`HostLogLevel`], bounded message and fields and
//! Rust-derived caller identities, exposed through [`RuntimeHandle::log_records`],
//! [`RuntimeHandle::log_records_after`], [`RuntimeHandle::drain_log_records`],
//! [`RuntimeHandle::clear_log_records`], [`RuntimeHandle::log_record_count`]
//! and [`RuntimeHandle::log_capacity`]. The sink defaults to
//! [`Runtime::DEFAULT_LOG_CAPACITY`] records (configurable with
//! [`Runtime::with_log_capacity`] or
//! [`Runtime::without_provider_with_log_capacity`]), rejects new records with
//! `LOG_FULL`/`QUEUE_FULL` instead of evicting accepted records, needs no
//! capability grant and never writes durable EventLog entries. A frontend log
//! viewer/UI, external or durable sink backends and a durable log archive
//! remain later milestones.

pub mod capability;
mod dispatcher;
pub mod durable;
mod error;
mod executor;
pub mod extensions;
mod identity;
pub mod interaction;
pub mod jobs;
mod log;
mod lua;
pub mod manifest;
mod model_stream;
mod network;
pub mod package;
mod process;
pub mod profile;
mod run_events;
pub mod run_protocol;
mod run_queue;
mod runtime;
mod storage;
#[cfg(feature = "test-support")]
mod test_support;
mod tool;
pub mod ui;

pub use capability::{
    CapabilityDeclaration, CapabilityGrant, CapabilityRequest, CapabilitySubject,
    CapabilityVersion, EffectiveGrants, HostCapabilityBroker, NetworkHost, StorageScope,
    ToolCapabilityPath,
};
pub use durable::{
    EventLogCodec, EventLogEntry, EventLogJsonCodec, EventLogKind, EventLogKindTag, EventLogLimits,
    EventLogRef, EventLogService, EventLogStore, EventLogStreamMetadata, EventLogVersion,
    EventSequence, EventStreamId, FileEventLogStore, LogEventId, MemoryEventLogStore, MessageEvent,
    ProjectionApplyOutcome, ProjectionCheckpoint, ProjectionCursor, ProjectionEngine, ProjectionId,
    ProjectionLimits, ProjectionReconnectOutcome, ProjectionReconnectRequest,
    ProjectionReconnectResponse, ProjectionReducer, ProjectionRevision, ProjectionSnapshot,
    ProjectionSpec, ProjectionUpdate, ProjectionUpdateOrder, ProjectionVersion,
    RunStatusChangeEvent, ToolCallEvent, ToolResultEvent, UserInputEvent, WorkflowTransitionEvent,
};
pub use error::{RuntimeError, RuntimeErrorCode};
pub use extensions::{
    BackendHookMode, BackendHookReport, BackendHookRequest, PromptCollection,
    PromptSectionContribution, PromptSectionRequest, BACKEND_HOOK_PROTOCOL_VERSION,
    MAX_BACKEND_HOOK_HANDLERS, MAX_BACKEND_HOOK_PAYLOAD_BYTES, MAX_PROMPT_CONTEXT_BYTES,
    MAX_PROMPT_SECTIONS, MAX_PROMPT_SECTION_BYTES, MAX_PROMPT_TOTAL_BYTES,
    PROMPT_SECTION_PROTOCOL_VERSION, SCOPED_EVENT_PROTOCOL_VERSION,
};
pub use freya_lua_host::{
    CallContext, CallPrincipal, Cancellation, HostDispatcher, HostInteractionRequest,
    HostJobRequest, HostLlmRequest, HostLlmResponse, HostLogLevel, HostLogRecord,
    HostNetworkRequest, HostProcessOutput, HostProcessRequest, HostProcessSandbox,
    HostStorageEntry, HostStorageScope, HostToolCall, HostValue, LuaHostError, LuaHostErrorCode,
    LuaViewRegistration, PackageSource, RealmLimits, RealmTrustMode, ValueLimits,
    MAX_NETWORK_HOST_BYTES, MAX_NETWORK_PAYLOAD_BYTES, MAX_NETWORK_RESPONSE_BYTES,
    MAX_NETWORK_TIMEOUT_MS, MAX_PROCESS_ARGUMENTS, MAX_PROCESS_ARGUMENT_BYTES,
    MAX_PROCESS_PROGRAM_BYTES, MAX_PROCESS_STDERR_BYTES, MAX_PROCESS_STDOUT_BYTES,
    MAX_PROCESS_TIMEOUT_MS, MAX_STORAGE_KEY_BYTES, MAX_STORAGE_LIST_ENTRIES,
    MAX_STORAGE_PREFIX_BYTES, MAX_STORAGE_VALUE_BYTES,
};
pub use identity::{AppInstanceId, RunId};
pub use interaction::{
    ApprovalDecision, InteractionHandle, InteractionKind, InteractionPrompt,
    InteractionProtocolVersion, InteractionRequest, InteractionRequestId, InteractionResolution,
    InteractionResponse, InteractionToken, PendingInteraction, PendingInteractionSnapshot,
};
pub use jobs::{
    JobContext, JobFailure, JobHandle, JobId, JobLimits, JobProtocolVersion, JobReceipt, JobRecord,
    JobSpec, JobState, JobSummary, JobWorkFuture,
};
pub use log::RuntimeLogRecord;
pub use lua::{
    LuaPackage, LuaPackageRuntime, LuaPluginFactory, LuaService, LuaToolSource, LUA_HOST_ADAPTER,
};
pub use manifest::{
    ConfigSchema, DeclaredSymbol, EntryPath, ExecutionPolicy, HostApiVersion, InstancePolicy,
    ManifestVersion, PackageDeclarations, PackageEngine, PackageId, PackageKind, PackageManifest,
    PackageMetadata, PackageUiDeclaration, PackageVersion, ResolvedEntryPath, ServiceName,
    SettingDeclaration, SettingKey, SettingKind,
};
pub use model_stream::ModelStreamLabel;
pub use package::{
    discover_packages, discover_repository_packages, repository_package_roots, AppBundle,
    DiscoveredPackage, DiscoveredPackages, InstalledPackage, LuaRocksAdapter, LuaRocksError,
    LuaRocksErrorCode, LuaRocksRequest, LuaRocksRunner, PackageInstallLimits, PackageReplacePolicy,
    PackageStore, PACKAGE_MANIFEST_FILE, PACKAGE_ROOT_README, REPOSITORY_PACKAGE_ROOTS,
};
pub use profile::{
    AppConfigSchemas, ModelId, ModelSelection, Profile, ProfileAppSettings, ProfileCodec,
    ProfileConfigAdapter, ProfileDefaults, ProfileFileAdapter, ProfileFileStorage, ProfileId,
    ProfileJsonCodec, ProfileName, ProfileStorage, ProfileStore, ProfileVersion, ProviderId,
    ResolvedProfile,
};
pub use run_events::{RunEventStreamOutcome, RunEventSubscription};
pub use run_protocol::{
    RunEvent, RunEventKind, RunEventSequence, RunInput, RunInputSequence, RunProtocolVersion,
    RunState, RunSteerReceipt, RunSteerRequest, RunStreamChunk, RunToolProgress,
};
pub use runtime::{
    AppStopReport, CapabilityBackends, ReloadOutcome, RunFuture, RunHandle, RunOutcome, Runtime,
    RuntimeHandle,
};
pub use ui::{
    UiActionBinding, UiActionBindings, UiActionRequest, UiActionToken, UiAlign, UiAsset, UiAssetId,
    UiAssetPixels, UiContributionId, UiImageFit, UiJustify, UiKey, UiLimits, UiNode, UiOption,
    UiProtocolVersion, UiRenderFailure, UiRenderGeneration, UiRenderJob, UiRenderOutcome,
    UiRenderRequest, UiRenderScheduler, UiSlot, UiSnapshot, UiSpacing, UiStateStore, UiStyle,
    UiTone, UiTree, UiVariant, UiViewProvider, UiViewRegistration, UiViewSnapshot,
    MAX_UI_ASSETS_PER_INSTANCE, MAX_UI_ASSET_DIMENSION, MAX_UI_ASSET_NAME_BYTES,
    MAX_UI_ASSET_RGBA_BYTES,
};
