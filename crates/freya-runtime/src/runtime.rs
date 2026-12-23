//! App instances, runs and the composition root that binds Lua to the kernel.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::ops::Deref;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use freya_capabilities::{NetworkBackend, ProcessBackend, StorageBackend};
use freya_kernel::{
    EventKey, Generation, Kernel, KernelError, KernelName, PluginFactory, PluginId, PluginState,
    PluginVersion, Scope, ScopeVisibility, ServiceKey,
};
use freya_lua_host::{
    CallContext, CallPrincipal, CallbackId, Cancellation, HostJobRequest, HostValue, LuaHost,
    LuaHostError, RealmLimits, RealmTrustMode, ValueLimits,
};

use crate::log::{LogCaller, LogSink, RuntimeLogRecord, DEFAULT_LOG_CAPACITY};
use crate::lua::{
    LuaPackage, LuaPackageRuntime, LuaPluginFactory, LuaService, LuaToolSource, LUA_HOST_ADAPTER,
};
use purr_kit::inference::{Decider, DecisionRequest, DecisionResponse, ModelRef, Provider};
use purr_kit::message::ToolDefinition;
use purr_kit::tool::Registry;

use crate::capability::{
    CapabilityAuthority, CapabilityDeclaration, CapabilityGrant, CapabilitySubject, EffectiveGrants,
};
use crate::dispatcher::RuntimeDispatcher;
use crate::durable::{
    append_package_reload, append_run_status, append_tool_call, append_tool_result,
    append_user_input, package_event_stream, run_event_stream, tool_event_stream,
    tool_success_payload, EventLogEntry, EventLogKind, EventLogService, EventLogStreamMetadata,
    EventSequence, EventStreamId, PackageReloadFact,
};
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::executor::HostExecutor;
use crate::identity::{AppInstanceId, RunId};
use crate::interaction::{
    interaction_rejected, InteractionCoordinator, InteractionHandle, InteractionPrompt,
    InteractionRequestId, InteractionResolution, InteractionResponse, InteractionToken,
    PendingInteraction, PendingInteractionSnapshot, DEFAULT_INTERACTION_CAPACITY,
};
use crate::jobs::{
    job_not_found, job_rejected, wait_for_outcome, JobContext, JobCoordinator, JobExecutionOutcome,
    JobFailure, JobHandle, JobId, JobLimits, JobReceipt, JobRecord, JobSpec, JobSummary,
    JobWaitStart, JobWork, JobWorkFuture, StartedJob, DEFAULT_JOB_CAPACITY,
    DEFAULT_JOB_CONCURRENCY, DEFAULT_RETAINED_TERMINAL_JOBS,
};
use crate::manifest::PackageKind;
use crate::network::NetworkAuthority;
use crate::package::DiscoveredPackage;
use crate::process::ProcessAuthority;
use crate::run_events::{
    validate_public_run_event, ClosedRunEventStreams, RunEventStream, RunEventSubscription,
    DEFAULT_RETAINED_RUN_EVENT_STREAMS as RUN_EVENT_RETENTION_DEFAULT,
    DEFAULT_RUN_EVENT_HISTORY_CAPACITY as RUN_EVENT_HISTORY_DEFAULT,
};
use crate::run_protocol::{
    RunEvent, RunEventKind, RunEventSequence, RunInput, RunInputSequence, RunState,
    RunSteerReceipt, RunSteerRequest,
};
use crate::run_queue::{
    run_input_rejected, RunInputQueue, DEFAULT_RUN_INPUT_CAPACITY as RUN_INPUT_DEFAULT_CAPACITY,
};
use crate::storage::StorageAuthority;
use crate::tool::{
    call_registered, content_to_value, execution_failure_payload, prepare_tool_call,
    runtime_execution_error, runtime_guard_error, GuardFailure,
};
use crate::ui::{
    LuaPackageRole, UiActionBinding, UiActionRequest, UiActionToken, UiAssetId, UiAssetPixels,
    UiCoordinator, UiRenderJob, UiSnapshot, RUNTIME_UI_ADAPTER, UI_CONTRIBUTION_DUPLICATE_CODE,
    UI_SLOT_UNAUTHORIZED_CODE,
};
use tokio::sync::{oneshot, watch, Notify};

/// A cancellable Lua application run.
pub type RunFuture =
    Pin<Box<dyn Future<Output = Result<RunOutcome, RuntimeError>> + Send + 'static>>;

/// Process-wide run sequence so a run identity from one runtime never collides
/// with another runtime's active runs in the same process.
static NEXT_RUN: AtomicU64 = AtomicU64::new(1);

/// Process-wide app-instance sequence so an app instance identity from one
/// runtime never collides with another runtime's stopped identities in a
/// shared storage backend.
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// A purr-kit decider for a runtime with no configured model provider.
///
/// [`Provider::from_decider`] carries no generator or embedder, so purr-kit
/// already refuses generation and embedding with a structured `Unsupported`
/// error; this decider applies the same failure to judgments instead of
/// fabricating an answer.
struct NoModelProviderDecider;

#[async_trait::async_trait]
impl Decider for NoModelProviderDecider {
    async fn decide(
        &self,
        _model: &ModelRef,
        _request: DecisionRequest,
    ) -> purr_kit::Result<DecisionResponse> {
        Err(purr_kit::Error::unsupported(
            "this runtime has no configured model provider",
        ))
    }
}

fn no_model_provider() -> Provider {
    Provider::from_decider(Arc::new(NoModelProviderDecider))
}

/// Host-configured replaceable capability backends for one runtime.
///
/// Each capability backend is optional and owned by the host composition: the
/// storage backend owns roots, namespaces and quotas; the network backend owns
/// the exact-host policy, request/response limits, transport and deadline
/// timer; and the process backend owns the executable allowlist, fixed working
/// directory, environment, output quotas, deadline and runner. A capability
/// whose backend is absent fails closed with its structured unavailable code
/// before any operation runs. Lua never receives a backend, access token,
/// root, path, host allowlist, executable path, environment value, transport
/// setting or runner.
pub struct CapabilityBackends {
    storage: Option<Arc<dyn StorageBackend>>,
    network: Option<Arc<dyn NetworkBackend>>,
    process: Option<Arc<dyn ProcessBackend>>,
}

impl CapabilityBackends {
    /// Creates an empty backend configuration that fails every capability
    /// closed and grants nothing.
    pub fn new() -> Self {
        Self {
            storage: None,
            network: None,
            process: None,
        }
    }

    /// Configures a host-owned app-private storage backend.
    pub fn with_storage(mut self, storage: Arc<dyn StorageBackend>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Configures a host-owned network capability backend.
    pub fn with_network(mut self, network: Arc<dyn NetworkBackend>) -> Self {
        self.network = Some(network);
        self
    }

    /// Configures a host-owned process capability backend.
    pub fn with_process(mut self, process: Arc<dyn ProcessBackend>) -> Self {
        self.process = Some(process);
        self
    }
}

impl Default for CapabilityBackends {
    fn default() -> Self {
        Self::new()
    }
}

/// The composition root that owns the kernel, the Lua host and app instances.
pub struct Runtime {
    handle: RuntimeHandle,
}

impl Runtime {
    /// The default maximum number of pending steer inputs held per active run.
    ///
    /// A full queue rejects a new steer request immediately with
    /// [`RuntimeErrorCode::RunInputRejected`] instead of blocking. Hosts that
    /// need a different bound use [`Runtime::with_run_input_capacity`].
    pub const DEFAULT_RUN_INPUT_CAPACITY: usize = RUN_INPUT_DEFAULT_CAPACITY;

    /// The default maximum number of transient events retained per run stream.
    ///
    /// A subscriber that falls behind this bounded history receives an explicit
    /// [`RunEventStreamOutcome::Lagged`](crate::RunEventStreamOutcome::Lagged)
    /// signal and resumes at the oldest retained event instead of growing
    /// per-subscriber memory or blocking the runtime. Run events are transient
    /// and never durable EventLog facts.
    pub const DEFAULT_RUN_EVENT_HISTORY_CAPACITY: usize = RUN_EVENT_HISTORY_DEFAULT;

    /// The default maximum number of pending interaction requests per app
    /// instance.
    ///
    /// A full pending table rejects a new interaction request immediately with
    /// [`RuntimeErrorCode::InteractionRejected`] instead of blocking. Hosts
    /// that need a different bound use [`Runtime::with_interaction_capacity`].
    pub const DEFAULT_INTERACTION_CAPACITY: usize = DEFAULT_INTERACTION_CAPACITY;

    /// The default maximum number of closed run event streams retained for
    /// subscriptions created after a run reaches its terminal state.
    ///
    /// Each retained stream keeps at most
    /// [`Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY`] events. Once the bound is
    /// exceeded the oldest closed stream is evicted and later subscriptions for
    /// that run reject with [`RuntimeErrorCode::RunNotFound`].
    pub const DEFAULT_RETAINED_RUN_EVENT_STREAMS: usize = RUN_EVENT_RETENTION_DEFAULT;

    /// The default maximum number of non-terminal background jobs held by one
    /// app instance.
    ///
    /// A full active table rejects a new submission with
    /// [`RuntimeErrorCode::JobFull`] instead of blocking. Hosts that need a
    /// different bound use [`Runtime::with_job_limits`].
    pub const DEFAULT_JOB_CAPACITY: usize = DEFAULT_JOB_CAPACITY;

    /// The default maximum number of background jobs executing concurrently
    /// in one app instance.
    pub const DEFAULT_JOB_CONCURRENCY: usize = DEFAULT_JOB_CONCURRENCY;

    /// The default maximum number of terminal job records retained per app
    /// instance. Once exceeded the oldest terminal record is evicted and later
    /// host lookups for it report [`RuntimeErrorCode::JobNotFound`].
    pub const DEFAULT_RETAINED_TERMINAL_JOBS: usize = DEFAULT_RETAINED_TERMINAL_JOBS;

    /// The default maximum number of structured diagnostic records retained by
    /// the runtime-wide in-memory log sink.
    ///
    /// A full sink rejects a new `freya.log` record with
    /// [`RuntimeErrorCode::LogFull`] (observed by Lua as `QUEUE_FULL`) instead
    /// of evicting an accepted record or blocking. Hosts that need a different
    /// bound use [`Runtime::with_log_capacity`]. Log records are in-memory
    /// diagnostics and never durable EventLog entries.
    pub const DEFAULT_LOG_CAPACITY: usize = DEFAULT_LOG_CAPACITY;

    /// Creates a runtime with the default App Managed Lua budget, the default
    /// per-run steer input capacity and a volatile in-memory event log
    /// service.
    ///
    /// The runtime starts its Tokio host executor here, so provider futures
    /// always have a real reactor even though Lua realms run on plain owner
    /// threads. Hosts that need durable event log facts across process
    /// restarts use [`Runtime::with_event_log`] with an [`EventLogService`]
    /// opened over a file-backed or other durable [`EventLogStore`]
    /// ([`RuntimeHandle::append_event`] and the read APIs stay the same).
    ///
    /// [`EventLogStore`]: crate::EventLogStore
    pub fn new(provider: Provider) -> Self {
        Self::with_event_log(provider, Arc::new(EventLogService::in_memory()))
    }

    /// Creates a runtime with no configured model provider.
    ///
    /// This honest production constructor serves desktop and other hosts whose
    /// current slice has no model backend: the kernel, Lua host, app instances,
    /// UI snapshots, action dispatch and tool calls are the same as
    /// [`Runtime::new`], while every model operation fails with a structured
    /// `Unsupported` provider error instead of fabricating a response or
    /// forcing the host to depend on purr-kit. It is not a test-only seam and
    /// grants no additional authority.
    pub fn without_provider() -> Self {
        Self::new(no_model_provider())
    }

    /// Creates a runtime with an explicit runtime-owned durable event log
    /// service.
    ///
    /// The service may be opened over [`FileEventLogStore`] for durable file
    /// persistence or over any other [`EventLogStore`] implementation;
    /// [`RuntimeHandle::append_event`] validates the live app instance before
    /// delegating to the service. The runtime keeps its default App Managed
    /// Lua budget, per-run steer input capacity and per-instance interaction
    /// capacity.
    ///
    /// [`FileEventLogStore`]: crate::FileEventLogStore
    /// [`EventLogStore`]: crate::EventLogStore
    pub fn with_event_log(provider: Provider, event_log: Arc<EventLogService>) -> Self {
        let state = Arc::new(RuntimeState::new(
            provider,
            RealmLimits::default().value_limits,
            Self::DEFAULT_RUN_INPUT_CAPACITY,
            Self::DEFAULT_INTERACTION_CAPACITY,
            JobLimits::default(),
            event_log,
            CapabilityBackends::new(),
        ));
        let lua_host = LuaHost::new(Arc::new(RuntimeDispatcher {
            state: Arc::downgrade(&state),
        }));
        Self::assemble(state, lua_host)
    }

    /// Creates a provider-less runtime with an explicit runtime-owned durable
    /// event log service.
    ///
    /// This is the provider-less form of [`Runtime::with_event_log`] for
    /// desktop hosts and tests that configure file-backed event log
    /// persistence without a model provider. It grants no additional authority
    /// and rejects every model operation with the same structured unsupported
    /// provider error as [`Runtime::without_provider`].
    pub fn without_provider_with_event_log(event_log: Arc<EventLogService>) -> Self {
        Self::with_event_log(no_model_provider(), event_log)
    }

    /// Creates a runtime with an explicit bounded structured log sink
    /// capacity.
    ///
    /// The runtime keeps one bounded in-memory sink for `freya.log`
    /// diagnostics, sized to [`Runtime::DEFAULT_LOG_CAPACITY`] by default.
    /// Accepted records stay readable through [`RuntimeHandle::log_records`],
    /// [`RuntimeHandle::log_records_after`],
    /// [`RuntimeHandle::drain_log_records`] and
    /// [`RuntimeHandle::clear_log_records`] until drained or cleared. A full
    /// sink rejects a new record with [`RuntimeErrorCode::LogFull`] (observed
    /// by Lua as `QUEUE_FULL`) instead of blocking or evicting an accepted
    /// record. Log records are diagnostic data only: they need no capability
    /// grant and are never durable EventLog entries. Other configuration
    /// bounds keep their defaults.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `capacity` is zero.
    pub fn with_log_capacity(provider: Provider, capacity: usize) -> Result<Self, RuntimeError> {
        if capacity == 0 {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "the runtime log sink capacity must be greater than zero",
            ));
        }
        let mut state = RuntimeState::new(
            provider,
            RealmLimits::default().value_limits,
            Self::DEFAULT_RUN_INPUT_CAPACITY,
            Self::DEFAULT_INTERACTION_CAPACITY,
            JobLimits::default(),
            Arc::new(EventLogService::in_memory()),
            CapabilityBackends::new(),
        );
        state.logs = LogSink::new(capacity);
        let state = Arc::new(state);
        let lua_host = LuaHost::new(Arc::new(RuntimeDispatcher {
            state: Arc::downgrade(&state),
        }));
        Ok(Self::assemble(state, lua_host))
    }

    /// Creates a provider-less runtime with an explicit bounded structured log
    /// sink capacity.
    ///
    /// This is the provider-less form of [`Runtime::with_log_capacity`] for
    /// desktop hosts and tests that configure the log sink without a model
    /// provider. It grants no additional authority and rejects every model
    /// operation with the same structured unsupported provider error as
    /// [`Runtime::without_provider`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `capacity` is zero.
    pub fn without_provider_with_log_capacity(capacity: usize) -> Result<Self, RuntimeError> {
        Self::with_log_capacity(no_model_provider(), capacity)
    }

    /// Creates a runtime with a host-configured app-private storage backend.
    ///
    /// The host owns the backend instance, its root directory, namespace layout
    /// and [`StorageLimits`](freya_capabilities::StorageLimits). The runtime
    /// never accepts a backend path, root, namespace or access token from Lua
    /// and never issues storage access on its own: every `freya.storage`
    /// operation resolves the live caller activation, requires an exact
    /// host-declared and host-approved `CapabilityRequest::Storage(scope)` grant
    /// in the Host Capability Broker, and only then asks the backend to issue
    /// an access for the runtime-resolved app package, app instance and scope.
    /// Plugin unload or reload, activation rollback, instance stop or abort,
    /// host capability revocation and runtime drop revoke issued accesses, and
    /// an instance stop asks the backend to clear its ephemeral namespace while
    /// preserving app-persistent storage. A runtime created without a storage
    /// backend fails every storage operation closed with a structured
    /// `STORAGE_UNAVAILABLE` error.
    pub fn with_storage_backend(provider: Provider, storage: Arc<dyn StorageBackend>) -> Self {
        Self::with_capability_backends(provider, CapabilityBackends::new().with_storage(storage))
    }

    /// Creates a provider-less runtime with a host-configured app-private
    /// storage backend.
    ///
    /// This is the provider-less form of [`Runtime::with_storage_backend`] for
    /// hosts and tests that configure host-owned app storage without a model
    /// provider. It grants no additional authority and rejects every model
    /// operation with the same structured unsupported provider error as
    /// [`Runtime::without_provider`].
    pub fn without_provider_with_storage_backend(storage: Arc<dyn StorageBackend>) -> Self {
        Self::with_storage_backend(no_model_provider(), storage)
    }

    /// Creates a runtime with host-configured capability backends.
    ///
    /// The backends are the host-owned storage, network and process adapters.
    /// Missing backends fail their capability closed with structured
    /// `STORAGE_UNAVAILABLE`, `NETWORK_UNAVAILABLE` or `PROCESS_UNAVAILABLE`
    /// errors; an operation always resolves the live caller activation and
    /// requires an exact host-approved capability grant in the Host Capability
    /// Broker before any backend access is issued or used. Plugin unload or
    /// reload, activation rollback, instance stop or abort, host capability
    /// revocation and runtime drop revoke issued accesses and ask the backends
    /// to stop stopped instances. The runtime never reads a backend root, path,
    /// host allowlist, executable path, environment, transport or access token
    /// from Lua.
    pub fn with_capability_backends(provider: Provider, backends: CapabilityBackends) -> Self {
        let state = Arc::new(RuntimeState::new(
            provider,
            RealmLimits::default().value_limits,
            Self::DEFAULT_RUN_INPUT_CAPACITY,
            Self::DEFAULT_INTERACTION_CAPACITY,
            JobLimits::default(),
            Arc::new(EventLogService::in_memory()),
            backends,
        ));
        let lua_host = LuaHost::new(Arc::new(RuntimeDispatcher {
            state: Arc::downgrade(&state),
        }));
        Self::assemble(state, lua_host)
    }

    /// Creates a provider-less runtime with host-configured capability
    /// backends.
    ///
    /// This is the provider-less form of
    /// [`Runtime::with_capability_backends`] for hosts and tests that configure
    /// host-owned storage, network or process backends without a model
    /// provider. It grants no additional authority and rejects every model
    /// operation with the same structured unsupported provider error as
    /// [`Runtime::without_provider`].
    pub fn without_provider_with_capability_backends(backends: CapabilityBackends) -> Self {
        Self::with_capability_backends(no_model_provider(), backends)
    }

    /// Creates a runtime with a host-configured network capability backend.
    ///
    /// The host owns the backend instance, its exact-host policy, request and
    /// response limits, transport and deadline timer. Every `freya.network`
    /// request requires an exact host-declared and host-approved
    /// `CapabilityRequest::Network(host)` grant before the backend issues a
    /// host-scoped access or sends a request. A runtime without a network
    /// backend fails every network request closed with a structured
    /// `NETWORK_UNAVAILABLE` error.
    pub fn with_network_backend(provider: Provider, network: Arc<dyn NetworkBackend>) -> Self {
        Self::with_capability_backends(provider, CapabilityBackends::new().with_network(network))
    }

    /// Creates a provider-less runtime with a host-configured network backend.
    ///
    /// This is the provider-less form of [`Runtime::with_network_backend`].
    pub fn without_provider_with_network_backend(network: Arc<dyn NetworkBackend>) -> Self {
        Self::with_network_backend(no_model_provider(), network)
    }

    /// Creates a runtime with a host-configured process capability backend.
    ///
    /// The host owns the backend instance, its closed executable allowlist,
    /// fixed working directory, environment and runner. Every
    /// `freya.process` run requires a host-declared and host-approved
    /// `CapabilityRequest::Process` grant before the backend issues an exact
    /// program-scoped access or runs a process. A runtime without a process
    /// backend fails every process run closed with a structured
    /// `PROCESS_UNAVAILABLE` error.
    pub fn with_process_backend(provider: Provider, process: Arc<dyn ProcessBackend>) -> Self {
        Self::with_capability_backends(provider, CapabilityBackends::new().with_process(process))
    }

    /// Creates a provider-less runtime with a host-configured process backend.
    ///
    /// This is the provider-less form of [`Runtime::with_process_backend`].
    pub fn without_provider_with_process_backend(process: Arc<dyn ProcessBackend>) -> Self {
        Self::with_process_backend(no_model_provider(), process)
    }

    /// Creates a runtime with an explicit Lua realm budget.
    ///
    /// # Errors
    ///
    /// A budget that cannot be enforced is rejected.
    pub fn with_lua_limits(provider: Provider, limits: RealmLimits) -> Result<Self, RuntimeError> {
        limits.validate().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        let state = Arc::new(RuntimeState::new(
            provider,
            limits.value_limits,
            Self::DEFAULT_RUN_INPUT_CAPACITY,
            Self::DEFAULT_INTERACTION_CAPACITY,
            JobLimits::default(),
            Arc::new(EventLogService::in_memory()),
            CapabilityBackends::new(),
        ));
        let lua_host = LuaHost::with_limits(
            Arc::new(RuntimeDispatcher {
                state: Arc::downgrade(&state),
            }),
            limits,
        )
        .map_err(|error| RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string()))?;
        Ok(Self::assemble(state, lua_host))
    }

    /// Creates a runtime with an explicit per-run steer input queue capacity.
    ///
    /// The capacity bounds how many accepted steer inputs one active run may
    /// hold before [`RuntimeHandle::steer_run`] rejects further requests with
    /// [`RuntimeErrorCode::RunInputRejected`] without blocking.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `capacity` is zero.
    pub fn with_run_input_capacity(
        provider: Provider,
        capacity: usize,
    ) -> Result<Self, RuntimeError> {
        if capacity == 0 {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "the per-run steer input capacity must be greater than zero",
            ));
        }
        let state = Arc::new(RuntimeState::new(
            provider,
            RealmLimits::default().value_limits,
            capacity,
            Self::DEFAULT_INTERACTION_CAPACITY,
            JobLimits::default(),
            Arc::new(EventLogService::in_memory()),
            CapabilityBackends::new(),
        ));
        let lua_host = LuaHost::new(Arc::new(RuntimeDispatcher {
            state: Arc::downgrade(&state),
        }));
        Ok(Self::assemble(state, lua_host))
    }

    /// Creates a runtime with an explicit per-instance pending interaction
    /// capacity.
    ///
    /// The capacity bounds how many pending interaction requests one app
    /// instance may hold before
    /// [`RuntimeHandle::request_interaction`] rejects further requests with
    /// [`RuntimeErrorCode::InteractionRejected`] without blocking.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `capacity` is zero.
    pub fn with_interaction_capacity(
        provider: Provider,
        capacity: usize,
    ) -> Result<Self, RuntimeError> {
        if capacity == 0 {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "the per-instance pending interaction capacity must be greater than zero",
            ));
        }
        let state = Arc::new(RuntimeState::new(
            provider,
            RealmLimits::default().value_limits,
            Self::DEFAULT_RUN_INPUT_CAPACITY,
            capacity,
            JobLimits::default(),
            Arc::new(EventLogService::in_memory()),
            CapabilityBackends::new(),
        ));
        let lua_host = LuaHost::new(Arc::new(RuntimeDispatcher {
            state: Arc::downgrade(&state),
        }));
        Ok(Self::assemble(state, lua_host))
    }

    /// Creates a runtime with explicit background job capacity and concurrency
    /// bounds over a volatile in-memory event log service.
    ///
    /// `max_active_jobs` bounds queued and running jobs per app instance and
    /// rejects further submissions with [`RuntimeErrorCode::JobFull`];
    /// `max_concurrent_jobs` bounds how many jobs of one app instance execute
    /// at once. Terminal job records retain
    /// [`Runtime::DEFAULT_RETAINED_TERMINAL_JOBS`] entries per instance. Hosts
    /// that need durable job facts pass an explicit event log service to
    /// [`Runtime::with_event_log`], which uses the default job limits.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when either bound is zero.
    pub fn with_job_limits(
        provider: Provider,
        max_active_jobs: usize,
        max_concurrent_jobs: usize,
    ) -> Result<Self, RuntimeError> {
        let job_limits = JobLimits::new(
            max_active_jobs,
            max_concurrent_jobs,
            Self::DEFAULT_RETAINED_TERMINAL_JOBS,
        )?;
        let state = Arc::new(RuntimeState::new(
            provider,
            RealmLimits::default().value_limits,
            Self::DEFAULT_RUN_INPUT_CAPACITY,
            Self::DEFAULT_INTERACTION_CAPACITY,
            job_limits,
            Arc::new(EventLogService::in_memory()),
            CapabilityBackends::new(),
        ));
        let lua_host = LuaHost::new(Arc::new(RuntimeDispatcher {
            state: Arc::downgrade(&state),
        }));
        Ok(Self::assemble(state, lua_host))
    }

    fn assemble(state: Arc<RuntimeState>, lua_host: LuaHost) -> Self {
        Self {
            handle: RuntimeHandle {
                inner: Arc::new(RuntimeInner { state, lua_host }),
            },
        }
    }

    /// Returns a lightweight handle for frontends and test drivers.
    pub fn handle(&self) -> RuntimeHandle {
        self.handle.clone()
    }
}

impl Deref for Runtime {
    type Target = RuntimeHandle;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

/// A cloneable runtime handle. It never exposes the kernel, a scope or Lua state.
#[derive(Clone)]
pub struct RuntimeHandle {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    state: Arc<RuntimeState>,
    lua_host: LuaHost,
}

/// One live caller binding as resolved from a Rust-attached [`CallContext`].
///
/// `plugin`, `generation` and `runtime` identify the executing activation for
/// lifecycle, UI ownership, interaction and job binding, while `subject` is the
/// capability principal capability checks must evaluate: either the executing
/// activation itself or the validated original caller of a delegated service
/// call.
pub(crate) struct CallerBinding {
    pub(crate) instance: Arc<AppInstance>,
    pub(crate) plugin: PluginId,
    pub(crate) generation: Generation,
    pub(crate) runtime: Arc<LuaPackageRuntime>,
    pub(crate) subject: CapabilitySubject,
}

pub(crate) struct RuntimeState {
    pub(crate) kernel: Kernel,
    pub(crate) provider: Provider,
    pub(crate) host: HostExecutor,
    pub(crate) capabilities: Arc<CapabilityAuthority>,
    pub(crate) storage: Arc<StorageAuthority>,
    pub(crate) network: Arc<NetworkAuthority>,
    pub(crate) process: Arc<ProcessAuthority>,
    pub(crate) event_log: Arc<EventLogService>,
    pub(crate) logs: LogSink,
    pub(crate) instances: Mutex<BTreeMap<KernelName, Arc<AppInstance>>>,
    runs: Mutex<RunTable>,
    run_input_capacity: usize,
    interaction_capacity: usize,
    job_limits: JobLimits,
    pub(crate) value_limits: ValueLimits,
}

struct RunTable {
    active: BTreeMap<KernelName, RunRecord>,
    closed_events: ClosedRunEventStreams,
}

impl RunTable {
    fn new(retained_closed_streams: usize) -> Self {
        Self {
            active: BTreeMap::new(),
            closed_events: ClosedRunEventStreams::new(retained_closed_streams),
        }
    }

    fn stream(&self, run: &RunId) -> Option<Arc<RunEventStream>> {
        if let Some(record) = self.active.get(run.as_name()) {
            return Some(Arc::clone(&record.events));
        }
        self.closed_events.get(run)
    }

    /// Removes an active run record, publishes its terminal event, closes its
    /// stream and retains the closed stream for late subscriptions.
    ///
    /// The terminal `run_status_change` durable fact is appended while the
    /// runs lock is held and before the record disappears, so each run records
    /// exactly one terminal transition after its optional `Cancelling`
    /// transition. A failed durable append never aborts the terminal close or
    /// blocks the caller; the lifecycle transition still completes.
    fn finish(
        &mut self,
        run: &KernelName,
        terminal: RunState,
        event_log: &EventLogService,
    ) -> Option<FinishedRun> {
        let record = self.active.remove(run)?;
        let instance = AppInstanceId::from_name(record.instance.clone());
        let _recorded = append_run_status(event_log, &instance, &record.run, terminal);
        // The active record owns an open stream with sequence capacity. A
        // publication failure here would only mean the stream was already
        // closed, which the run lifecycle forbids; the close still wakes every
        // subscriber and the stream remains readable up to its retained tail.
        let _terminal = record.events.close_with_terminal(terminal);
        self.closed_events.retain(Arc::clone(&record.events));
        Some(FinishedRun {
            run: record.run,
            instance: record.instance,
        })
    }
}

/// The run identity and owning app instance removed when a run finishes.
struct FinishedRun {
    run: RunId,
    instance: KernelName,
}

struct RunRecord {
    run: RunId,
    instance: KernelName,
    plugin: KernelName,
    generation: Generation,
    cancellation: Cancellation,
    state: RunState,
    inputs: RunInputQueue,
    events: Arc<RunEventStream>,
}

/// One active run that a streaming model call publishes transient chunks into.
pub(crate) struct ModelStreamRun {
    pub(crate) run: RunId,
    pub(crate) cancellation: Cancellation,
}

impl RunRecord {
    /// Requests cancellation, clears queued input and records the durable
    /// `Cancelling` run status transition once.
    ///
    /// The runs lock is held by every caller, so the state check and the
    /// durable append are serialised with start and finish transitions. A
    /// failed durable append leaves cancellation and the in-memory lifecycle
    /// intact; it never panics, hangs or retries into a duplicate transition.
    fn cancel(&mut self, event_log: &EventLogService) {
        self.cancellation.cancel();
        self.inputs.clear();
        if self.state == RunState::Running {
            self.state = RunState::Cancelling;
            // The active record owns an open stream; a failed publication is
            // impossible while the record is registered and cancel has already
            // performed its state change.
            let _cancelling = self.events.publish_state(RunState::Cancelling);
            let instance = AppInstanceId::from_name(self.instance.clone());
            let _recorded =
                append_run_status(event_log, &instance, &self.run, RunState::Cancelling);
        }
    }
}

impl Drop for RuntimeState {
    fn drop(&mut self) {
        // Close every instance's job table before the host executor field is
        // dropped: the executor joins its spawned tasks, so an active job task
        // must observe cancellation first instead of waiting on a coordinator
        // that has not closed yet.
        let instances = match self.instances.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut stop_targets = Vec::new();
        for instance in instances.values() {
            instance.jobs.close("the runtime was dropped");
            stop_targets.push((
                instance.app_factory().package().id().as_str().to_owned(),
                instance.id.clone(),
            ));
        }
        drop(instances);
        // Revoke every issued storage, network and process access before the
        // backend fields are dropped, then stop every live instance on each
        // backend. Drop cannot report a cleanup error; revocation already
        // happened before any backend stop, so a failed cleanup stays
        // fail-closed.
        self.storage.revoke_all();
        self.network.revoke_all();
        self.process.revoke_all();
        for (app_id, instance_id) in stop_targets {
            let _stopped = self.storage.stop_instance(&app_id, &instance_id);
            let _stopped = self.network.stop_instance(&app_id, &instance_id);
            let _stopped = self.process.stop_instance(&app_id, &instance_id);
        }
    }
}

impl RuntimeState {
    fn new(
        provider: Provider,
        value_limits: ValueLimits,
        run_input_capacity: usize,
        interaction_capacity: usize,
        job_limits: JobLimits,
        event_log: Arc<EventLogService>,
        backends: CapabilityBackends,
    ) -> Self {
        let CapabilityBackends {
            storage: storage_backend,
            network: network_backend,
            process: process_backend,
        } = backends;
        let storage = Arc::new(StorageAuthority::new(storage_backend));
        let network = Arc::new(NetworkAuthority::new(network_backend));
        let process = Arc::new(ProcessAuthority::new(process_backend));
        let capabilities = Arc::new(CapabilityAuthority::with_authorities(
            Arc::clone(&storage),
            Arc::clone(&network),
            Arc::clone(&process),
        ));
        Self {
            kernel: Kernel::new(),
            provider,
            host: HostExecutor::start(),
            capabilities,
            storage,
            network,
            process,
            event_log,
            logs: LogSink::new(DEFAULT_LOG_CAPACITY),
            instances: Mutex::new(BTreeMap::new()),
            runs: Mutex::new(RunTable::new(RUN_EVENT_RETENTION_DEFAULT)),
            run_input_capacity,
            interaction_capacity,
            job_limits,
            value_limits,
        }
    }

    fn allocate_instance(&self) -> AppInstanceId {
        let sequence = NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed);
        AppInstanceId::from_name(KernelName::from_string(format!(
            "freya.instance.{sequence}"
        )))
    }

    fn allocate_run(&self) -> RunId {
        let sequence = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
        RunId::from_name(KernelName::from_string(format!("freya.run.{sequence}")))
    }

    /// Resolves the live executing activation named by a Rust-attached
    /// [`CallContext`].
    ///
    /// The app, instance, plugin identity and activation generation token are
    /// assigned or validated from live runtime state: the plugin must have a
    /// published `Active` kernel activation, the package runtime for that exact
    /// generation must be active, and the context's opaque activation
    /// generation token must match the live published generation. A missing,
    /// foreign, staged, stale, revoked or stopped binding fails closed with
    /// [`RuntimeErrorCode::CapabilityDenied`] before any capability, job,
    /// interaction or service side effect.
    fn resolve_caller_activation(
        &self,
        context: &CallContext,
    ) -> Result<
        (
            Arc<AppInstance>,
            PluginId,
            Generation,
            Arc<LuaPackageRuntime>,
        ),
        RuntimeError,
    > {
        let app_id = required_capability_identity(context.app_id(), "application")?;
        let instance_id = required_capability_identity(context.instance_id(), "app instance")?;
        let plugin_name = required_capability_identity(context.plugin_id(), "plugin")?;
        let instance = lock(&self.instances)
            .get(instance_id)
            .cloned()
            .ok_or_else(|| {
                capability_denied(format!(
                    "the caller app instance {instance_id} is not running"
                ))
            })?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(capability_denied(format!(
                "app instance {instance_id} has stopped"
            )));
        }
        if instance.app_factory().package().id().as_str() != app_id {
            return Err(capability_denied(format!(
                "the caller app `{app_id}` does not own app instance {instance_id}"
            )));
        }
        let plugin_id = PluginId::from_string(plugin_name.to_owned());
        let factory = instance.package_factory(&plugin_id).ok_or_else(|| {
            capability_denied(format!(
                "plugin {plugin_id} is not mounted in app instance {instance_id}"
            ))
        })?;
        let handle = self
            .kernel
            .plugin_handle_in(instance.scope.id(), &plugin_id)
            .ok_or_else(|| {
                capability_denied(format!(
                    "plugin {plugin_id} has no live activation in app instance {instance_id}"
                ))
            })?;
        if handle.state() != PluginState::Active {
            return Err(capability_denied(format!(
                "plugin {plugin_id} is not active in app instance {instance_id}"
            )));
        }
        let generation = handle.generation();
        let expected = activation_generation_token(generation);
        match context.activation_generation() {
            Some(token) if token == expected => {}
            Some(_) => {
                return Err(capability_denied(format!(
                    "the caller context activation generation does not match the live activation of plugin {plugin_id} in app instance {instance_id}"
                )))
            }
            None => {
                return Err(capability_denied(format!(
                    "the caller context for plugin {plugin_id} in app instance {instance_id} is missing its activation generation binding"
                )))
            }
        }
        let runtime = factory
            .active_runtime_for_generation(generation)
            .filter(|runtime| runtime.plugin_id() == &plugin_id)
            .ok_or_else(|| {
                capability_denied(format!(
                    "plugin {plugin_id} generation {generation} is not active in app instance {instance_id}"
                ))
            })?;
        Ok((instance, plugin_id, generation, runtime))
    }

    /// Resolves the capability subject of one delegated caller principal.
    ///
    /// The delegated principal originates from Rust, but it is revalidated
    /// against live runtime state on every capability resolution: its app,
    /// instance and scope must match the live app instance, and its plugin and
    /// generation must still name a published active activation with an active
    /// package runtime. A stale, unloaded or reloaded caller therefore loses
    /// delegated authority immediately instead of keeping an old grant.
    fn resolve_delegated_subject(
        &self,
        instance: &AppInstance,
        principal: &CallPrincipal,
    ) -> Result<CapabilitySubject, RuntimeError> {
        if principal.instance_id() != instance.id.as_str() {
            return Err(capability_denied(format!(
                "the delegated caller instance `{}` does not match app instance {}",
                principal.instance_id(),
                instance.id
            )));
        }
        let app_id = instance.app_factory().package().id().clone();
        if principal.app_id() != app_id.as_str() {
            return Err(capability_denied(format!(
                "the delegated caller app `{}` does not own app instance {}",
                principal.app_id(),
                instance.id
            )));
        }
        if principal.scope_id() != instance.scope.id().to_string() {
            return Err(capability_denied(format!(
                "the delegated caller scope does not match app instance {}",
                instance.id
            )));
        }
        let plugin_id = PluginId::from_string(principal.plugin_id().to_owned());
        let factory = instance.package_factory(&plugin_id).ok_or_else(|| {
            capability_denied(format!(
                "the delegated caller plugin {plugin_id} is not mounted in app instance {}",
                instance.id
            ))
        })?;
        let handle = self
            .kernel
            .plugin_handle_in(instance.scope.id(), &plugin_id)
            .ok_or_else(|| {
                capability_denied(format!(
                    "the delegated caller plugin {plugin_id} has no live activation in app instance {}",
                    instance.id
                ))
            })?;
        if handle.state() != PluginState::Active {
            return Err(capability_denied(format!(
                "the delegated caller plugin {plugin_id} is not active in app instance {}",
                instance.id
            )));
        }
        let generation = handle.generation();
        if principal.generation() != activation_generation_token(generation) {
            return Err(capability_denied(format!(
                "the delegated caller activation generation for plugin {plugin_id} is no longer live"
            )));
        }
        if factory
            .active_runtime_for_generation(generation)
            .filter(|runtime| runtime.plugin_id() == &plugin_id)
            .is_none()
        {
            return Err(capability_denied(format!(
                "the delegated caller plugin {plugin_id} generation {generation} is not active in app instance {}",
                instance.id
            )));
        }
        Ok(CapabilitySubject::new(
            app_id,
            instance.id.clone(),
            plugin_id,
            generation,
            instance.scope.id(),
        ))
    }

    /// Resolves one complete live caller binding: the executing activation and
    /// the capability subject it acts for.
    ///
    /// A delegated service callback keeps the executing activation's plugin,
    /// generation and runtime for lifecycle, UI, interaction and job binding,
    /// while its capability subject is the original caller principal validated
    /// against live state. The callee's own broader grants are never included.
    pub(crate) fn resolve_caller_binding(
        &self,
        context: &CallContext,
    ) -> Result<CallerBinding, RuntimeError> {
        let (instance, plugin, generation, runtime) = self.resolve_caller_activation(context)?;
        let subject = match context.delegated_principal() {
            Some(principal) => self.resolve_delegated_subject(&instance, principal)?,
            None => CapabilitySubject::new(
                instance.app_factory().package().id().clone(),
                instance.id.clone(),
                plugin.clone(),
                generation,
                instance.scope.id(),
            ),
        };
        Ok(CallerBinding {
            instance,
            plugin,
            generation,
            runtime,
            subject,
        })
    }

    /// Resolves the live caller binding for a Lua job operation.
    ///
    /// The app, instance, plugin identity and activation generation come from
    /// live runtime state keyed by the Rust-owned call context, and the context
    /// activation generation token must match the live published generation; a
    /// missing, foreign, staged, stale, revoked or stopped binding rejects with
    /// [`RuntimeErrorCode::JobRejected`]. Jobs are always bound to the executing
    /// activation so a provider reload or unload revokes them even when the
    /// callback acts for a delegated caller principal.
    pub(crate) fn resolve_job_caller(
        &self,
        context: &CallContext,
    ) -> Result<
        (
            Arc<AppInstance>,
            PluginId,
            Generation,
            Arc<LuaPackageRuntime>,
        ),
        RuntimeError,
    > {
        let binding = self
            .resolve_caller_binding(context)
            .map_err(|error| job_rejected(error.to_string()))?;
        Ok((
            binding.instance,
            binding.plugin,
            binding.generation,
            binding.runtime,
        ))
    }

    /// Resolves the live host-addressed plugin activation for one app instance.
    fn resolve_job_binding(
        &self,
        instance_id: &AppInstanceId,
        plugin: impl Into<KernelName>,
    ) -> Result<(Arc<AppInstance>, PluginId, Generation), RuntimeError> {
        let (instance, subject) =
            self.resolve_plugin_subject(instance_id, plugin)
                .map_err(|error| match error.code() {
                    RuntimeErrorCode::InstanceNotFound | RuntimeErrorCode::InstanceStopped => error,
                    _ => job_rejected(error.to_string()),
                })?;
        Ok((instance, subject.plugin_id().clone(), subject.generation()))
    }

    /// Finds the live app instance coordinator that holds one job identity.
    pub(crate) fn job_coordinator(
        &self,
        job_id: &JobId,
    ) -> Result<Arc<JobCoordinator>, RuntimeError> {
        let instances: Vec<Arc<AppInstance>> = lock(&self.instances).values().cloned().collect();
        instances
            .into_iter()
            .find(|instance| instance.jobs.has_job(*job_id))
            .map(|instance| Arc::clone(&instance.jobs))
            .ok_or_else(|| job_not_found(*job_id))
    }

    /// Submits one host work job and schedules ready queued jobs.
    fn submit_job(
        self: &Arc<Self>,
        instance_id: &AppInstanceId,
        plugin: impl Into<KernelName>,
        spec: JobSpec,
        work: JobWork,
    ) -> Result<JobHandle, RuntimeError> {
        let (instance, plugin_id, generation) = self.resolve_job_binding(instance_id, plugin)?;
        let (receipt, handle) = instance.jobs.submit(plugin_id, generation, spec, work)?;
        let _receipt = receipt;
        self.start_ready_jobs(&instance);
        Ok(handle)
    }

    /// Submits one Lua callback job for the live caller binding and schedules
    /// ready queued jobs.
    pub(crate) fn submit_lua_job(
        self: &Arc<Self>,
        context: &CallContext,
        request: HostJobRequest,
    ) -> Result<JobReceipt, RuntimeError> {
        let binding = self
            .resolve_caller_binding(context)
            .map_err(|error| job_rejected(error.to_string()))?;
        let CallerBinding {
            instance,
            plugin,
            generation,
            runtime,
            subject,
        } = binding;
        let spec = JobSpec::new(request.label, request.input)?;
        let base_context = instance.base_context.clone();
        let callback = request.callback;
        let lease = JobCallbackLease {
            runtime: Arc::clone(&runtime),
            callback,
        };
        let work_runtime = Arc::clone(&runtime);
        let work_plugin = plugin.clone();
        let work_generation = activation_generation_token(generation);
        let work_principal = call_principal_from_subject(&subject);
        let work: JobWork = Box::new(move |job_context: JobContext, input: HostValue| {
            let runtime = Arc::clone(&work_runtime);
            let context = base_context
                .clone()
                .with_plugin(work_plugin.as_str())
                .with_activation_generation(work_generation.clone())
                .with_delegated_principal(work_principal.clone())
                .with_cancellation(job_context.cancellation().clone());
            Box::pin(async move {
                let _lease = lease;
                match runtime.call_callback(callback, input, context).await {
                    Ok(value) => Ok(value),
                    Err(error) => Err(JobFailure::bounded(error.code().as_str(), error.message())),
                }
            })
        });
        let (receipt, handle) = instance.jobs.submit(plugin, generation, spec, work)?;
        drop(handle);
        self.start_ready_jobs(&instance);
        Ok(receipt)
    }

    /// Moves queued jobs into free concurrency slots and spawns their tasks.
    fn start_ready_jobs(self: &Arc<Self>, instance: &Arc<AppInstance>) {
        for started in instance.jobs.start_ready() {
            self.spawn_job_task(instance.id.clone(), Arc::clone(&instance.jobs), started);
        }
    }

    /// Spawns one work task and one supervising task on the host executor.
    ///
    /// The work task owns the closure and future, so a panic in either drops
    /// its result sender and the supervisor settles the job as failed without
    /// disturbing unrelated jobs, plugins or realms. Both tasks hold only a
    /// weak runtime reference, so a dropped runtime is never kept alive.
    fn spawn_job_task(
        self: &Arc<Self>,
        instance_id: AppInstanceId,
        coordinator: Arc<JobCoordinator>,
        started: StartedJob,
    ) {
        let StartedJob {
            job_id,
            context,
            input,
            work,
        } = started;
        let cancellation = context.cancellation().clone();
        let (sender, receiver) = oneshot::channel();
        let work_task = async move {
            let outcome = tokio::select! {
                biased;
                () = cancellation.cancelled() => JobExecutionOutcome::Cancelled,
                result = async move {
                    let future = work(context, input);
                    future.await
                } => match result {
                    Ok(value) => JobExecutionOutcome::Succeeded(value),
                    Err(failure) => JobExecutionOutcome::Failed(failure),
                },
            };
            let _sent = sender.send(outcome);
        };
        if let Err(error) = self.host.spawn(work_task) {
            coordinator.finish(
                job_id,
                JobExecutionOutcome::Failed(JobFailure::bounded(
                    "JOB_FAILED",
                    &format!("starting the job work failed: {}", error.message()),
                )),
            );
            return;
        }
        let weak = Arc::downgrade(self);
        let task_coordinator = Arc::clone(&coordinator);
        let supervisor = async move {
            let outcome = match receiver.await {
                Ok(outcome) => outcome,
                Err(_) => JobExecutionOutcome::Failed(JobFailure::bounded(
                    "JOB_PANICKED",
                    "the job work panicked or the host executor stopped",
                )),
            };
            task_coordinator.finish(job_id, outcome);
            if let Some(state) = weak.upgrade() {
                let instance = lock(&state.instances).get(instance_id.as_name()).cloned();
                if let Some(instance) = instance {
                    if !instance.is_stopped() {
                        state.start_ready_jobs(&instance);
                    }
                }
            }
        };
        if let Err(error) = self.host.spawn(supervisor) {
            coordinator.finish(
                job_id,
                JobExecutionOutcome::Failed(JobFailure::bounded(
                    "JOB_FAILED",
                    &format!("supervising the job work failed: {}", error.message()),
                )),
            );
        }
    }

    /// Queues one validated steer input for an active `Running` run and
    /// records it as a durable `user_input` fact on the run stream.
    ///
    /// The runs lock is acquired before the instances lock when both are
    /// needed; no path acquires them in the opposite order. Acceptance is
    /// atomic with durable persistence: when the event log append fails the
    /// queued input is rolled back and its per-run input sequence is restored,
    /// so a rejected steer leaves neither a consumable input nor a durable
    /// `user_input` fact.
    fn steer_run(
        &self,
        run_id: &RunId,
        input: HostValue,
    ) -> Result<RunInputSequence, RuntimeError> {
        let mut runs = lock(&self.runs);
        let record = runs
            .active
            .get_mut(run_id.as_name())
            .ok_or_else(|| run_input_rejected(format!("run {run_id} is not active")))?;
        if record.state != RunState::Running {
            return Err(run_input_rejected(format!(
                "run {run_id} is {} and does not accept steer input",
                record.state
            )));
        }
        if record.cancellation.is_cancelled() {
            record.cancel(&self.event_log);
            return Err(run_input_rejected(format!(
                "run {run_id} is cancelling and does not accept steer input"
            )));
        }
        if !self.instance_live(&record.instance) {
            return Err(run_input_rejected(format!(
                "app instance {} owning run {run_id} is not live",
                record.instance
            )));
        }
        let instance = AppInstanceId::from_name(record.instance.clone());
        let run = record.run.clone();
        let sequence = record.inputs.push(input.clone(), &self.value_limits)?;
        if let Err(error) = append_user_input(&self.event_log, &instance, &run, input) {
            let _rolled_back = record.inputs.rollback_last();
            return Err(error);
        }
        Ok(sequence)
    }

    /// Removes and returns the oldest queued input for one owned run.
    ///
    /// When `plugin` is present the queued input must belong to that plugin
    /// identity or to the app package of the same live instance while `plugin`
    /// names an active app-private plugin. That prevents an unmounted, foreign
    /// or stale plugin from consuming another run's input while allowing an
    /// app-private plugin such as the built-in default-loop plugin to consume
    /// steer input for the app-owned run it serves.
    fn take_run_input(
        &self,
        instance: &str,
        run: &str,
        plugin: Option<&str>,
    ) -> Result<Option<RunInput>, RuntimeError> {
        let mut runs = lock(&self.runs);
        let record = runs
            .active
            .get_mut(run)
            .ok_or_else(|| run_input_rejected(format!("run {run} is not active")))?;
        if record.instance.as_str() != instance {
            return Err(run_input_rejected(format!(
                "run {run} is owned by app instance {}, not {instance}",
                record.instance
            )));
        }
        if let Some(plugin) = plugin {
            if record.plugin.as_str() != plugin
                && !self.plugin_active_in_instance(record.instance.as_str(), plugin)
            {
                return Err(run_input_rejected(format!(
                    "run {run} is owned by plugin {}, not {plugin}",
                    record.plugin
                )));
            }
        }
        if record.state != RunState::Running {
            return Err(run_input_rejected(format!(
                "run {run} is {} and has no readable input",
                record.state
            )));
        }
        if record.cancellation.is_cancelled() {
            record.cancel(&self.event_log);
            return Err(run_input_rejected(format!(
                "run {run} is cancelling and has no readable input"
            )));
        }
        if !self.instance_live(&record.instance) {
            return Err(run_input_rejected(format!(
                "app instance {} owning run {run} is not live",
                record.instance
            )));
        }
        let run_id = record.run.clone();
        Ok(record.inputs.pop_front(&run_id))
    }

    /// Dequeues the next queued input named by a Lua-host call context.
    ///
    /// This is the runtime consumption seam for the Lua `freya.run` SDK: the
    /// calling context must carry the owning app instance, run and plugin
    /// identities, and the run must still be active `Running`.
    pub(crate) fn take_run_input_for_context(
        &self,
        context: &CallContext,
    ) -> Result<Option<RunInput>, RuntimeError> {
        let instance = context.instance_id().ok_or_else(|| {
            run_input_rejected("dequeuing run input requires an app instance identity")
        })?;
        let run = context
            .run_id()
            .ok_or_else(|| run_input_rejected("dequeuing run input requires a run identity"))?;
        let plugin = context
            .plugin_id()
            .ok_or_else(|| run_input_rejected("dequeuing run input requires a plugin identity"))?;
        if context.is_cancelled() {
            return Err(run_input_rejected("the caller context is cancelled"));
        }
        self.take_run_input(instance, run, Some(plugin))
    }

    /// Resolves the active `Running` run named by a Lua host call context for
    /// model streaming.
    ///
    /// Returns `None` when the context names no run, names no plugin identity,
    /// names a run that is not active for this runtime, belongs to another app
    /// instance, names an unmounted or stale plugin, is already `Cancelling`,
    /// or its app instance stopped. An active app-private plugin of the same
    /// instance may stream into an app-owned run, matching the run input and
    /// interaction binding rule. A `None` result is the documented signal to
    /// use non-streaming model generation: the call is outside an active run
    /// and must not publish run chunks.
    pub(crate) fn model_stream_run(
        &self,
        context: &CallContext,
        instance: &AppInstance,
    ) -> Option<ModelStreamRun> {
        let run = context.run_id()?;
        let plugin = context.plugin_id()?;
        if run.is_empty() || plugin.is_empty() {
            return None;
        }
        if instance.is_stopped() || instance.scope.is_closed() {
            return None;
        }
        let runs = lock(&self.runs);
        let name = KernelName::from_string(run.to_owned());
        let record = runs.active.get(&name)?;
        if record.instance != *instance.id.as_name() {
            return None;
        }
        if record.plugin.as_str() != plugin
            && !instance
                .active_package_runtimes()
                .iter()
                .any(|(plugin_id, runtime)| plugin_id.as_str() == plugin && runtime.is_active())
        {
            return None;
        }
        if record.state != RunState::Running || record.cancellation.is_cancelled() {
            return None;
        }
        Some(ModelStreamRun {
            run: record.run.clone(),
            cancellation: record.cancellation.clone(),
        })
    }

    /// Validates and publishes one generic run event on an active `Running`
    /// run owned by a live app instance.
    ///
    /// The runs lock serialises publication with lifecycle transitions, so
    /// concurrent emitters receive unique contiguous sequences in
    /// publication order and an event never follows the terminal close.
    pub(crate) fn emit_run_event(
        &self,
        run: &RunId,
        kind: RunEventKind,
    ) -> Result<RunEvent, RuntimeError> {
        validate_public_run_event(&kind, &self.value_limits)?;
        let mut runs = lock(&self.runs);
        let record = match runs.active.get_mut(run.as_name()) {
            Some(record) => record,
            None => {
                let message = if runs.closed_events.contains(run) {
                    format!("run {run} is terminal and its event stream is closed")
                } else {
                    format!("run {run} is not active in this runtime")
                };
                return Err(RuntimeError::new(RuntimeErrorCode::RunNotFound, message));
            }
        };
        if record.state != RunState::Running {
            return Err(RuntimeError::new(
                RuntimeErrorCode::EventFailed,
                format!(
                    "run {run} is {} and does not accept run events",
                    record.state
                ),
            ));
        }
        if record.cancellation.is_cancelled() {
            record.cancel(&self.event_log);
            return Err(RuntimeError::new(
                RuntimeErrorCode::EventFailed,
                format!("run {run} is cancelling and does not accept run events"),
            ));
        }
        if !self.instance_live(&record.instance) {
            return Err(RuntimeError::new(
                RuntimeErrorCode::EventFailed,
                format!(
                    "app instance {} owning run {run} is not live",
                    record.instance
                ),
            ));
        }
        record.events.publish(kind)
    }

    /// Subscribes to a run's bounded transient event stream from `since`
    /// inclusive.
    pub(crate) fn subscribe_run_events(
        &self,
        run: &RunId,
        since: RunEventSequence,
    ) -> Result<RunEventSubscription, RuntimeError> {
        let stream = {
            let runs = lock(&self.runs);
            runs.stream(run).ok_or_else(|| {
                RuntimeError::new(
                    RuntimeErrorCode::RunNotFound,
                    format!("run {run} has no active or retained event stream in this runtime"),
                )
            })?
        };
        Ok(stream.subscribe(since))
    }

    /// Removes an active run, publishes its terminal state event, closes its
    /// event stream and revokes every interaction request bound to the run.
    ///
    /// A terminal `run_status_change` durable fact is appended once while the
    /// runs lock is held. If the durable append fails the in-memory and
    /// transient lifecycle still completes without panicking or blocking.
    fn finish_run(&self, run: &KernelName, terminal: RunState) {
        let finished = lock(&self.runs).finish(run, terminal, &self.event_log);
        if let Some(finished) = finished {
            self.revoke_run_interactions(
                &finished.instance,
                &finished.run,
                "the owning run ended before the interaction was answered",
            );
        }
    }

    /// Cancels an active run and revokes every interaction request bound to it.
    ///
    /// Returns whether the run was still active. The runs lock is released
    /// before the instance table is read, so the lock order stays runs then
    /// instances when both are needed and no nested lock is held here.
    fn cancel_active_run(&self, run: &KernelName) -> bool {
        let active = {
            let mut runs = lock(&self.runs);
            match runs.active.get_mut(run) {
                Some(record) => {
                    record.cancel(&self.event_log);
                    Some((record.instance.clone(), record.run.clone()))
                }
                None => None,
            }
        };
        match active {
            Some((instance, run_id)) => {
                self.revoke_run_interactions(
                    &instance,
                    &run_id,
                    "the owning run was cancelled before the interaction was answered",
                );
                true
            }
            None => false,
        }
    }

    /// Cancels every active run whose record matches `predicate`.
    ///
    /// Matching names are collected under the runs lock and cancelled through
    /// [`RuntimeState::cancel_active_run`], which marks the run `Cancelling`,
    /// clears queued input and revokes the run's pending interactions. Hosts
    /// awaiting a handle observe the structured cancellation when its old realm
    /// callback returns or its handle is dropped.
    fn cancel_runs_where(&self, predicate: impl Fn(&RunRecord) -> bool) -> usize {
        let runs: Vec<KernelName> = {
            let table = lock(&self.runs);
            table
                .active
                .iter()
                .filter_map(|(name, record)| predicate(record).then_some(name.clone()))
                .collect()
        };
        let mut cancelled = 0;
        for run in runs {
            if self.cancel_active_run(&run) {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Revokes pending interactions bound to one run of one app instance.
    fn revoke_run_interactions(&self, instance: &KernelName, run: &RunId, reason: &str) {
        let instance = lock(&self.instances).get(instance).cloned();
        if let Some(instance) = instance {
            let _revoked = instance.interactions.revoke_run(run, reason);
        }
    }

    /// Resolves and validates the authoritative binding for one new interaction.
    ///
    /// The caller's [`CallContext`] supplies the app, app instance, plugin and
    /// optional run identities plus the opaque activation generation token; the
    /// runtime validates them against the live instance, the active kernel
    /// plugin generation, the package runtime's exact active generation and,
    /// when present, the active run owned by that instance and plugin. The
    /// activation generation token must match the live published generation, so
    /// a staged reload load or a stale old-generation callback is rejected
    /// before an interaction is registered. Kernel scope is never supplied by
    /// the caller, so a script cannot forge a binding to another activation.
    fn resolve_interaction_subject(
        &self,
        context: &CallContext,
    ) -> Result<(Arc<AppInstance>, CapabilitySubject, Option<RunId>), RuntimeError> {
        if context.is_cancelled() {
            return Err(interaction_rejected(
                "the caller context is cancelled and cannot request an interaction",
            ));
        }
        let app_id = required_interaction_identity(context.app_id(), "application")?;
        let instance_id = required_interaction_identity(context.instance_id(), "app instance")?;
        let plugin_id = required_interaction_identity(context.plugin_id(), "plugin")?;
        let instance = {
            let instances = lock(&self.instances);
            instances.get(instance_id).cloned()
        }
        .ok_or_else(|| {
            interaction_rejected(format!("app instance {instance_id} is not running"))
        })?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(interaction_rejected(format!(
                "app instance {instance_id} has stopped and cannot request an interaction"
            )));
        }
        let app_package = instance.app_factory().package().id().clone();
        if app_package.as_str() != app_id {
            return Err(interaction_rejected(format!(
                "the caller app `{app_id}` does not own app instance {instance_id}"
            )));
        }
        let plugin = PluginId::from_string(plugin_id.to_owned());
        let factory = instance.package_factory(&plugin).ok_or_else(|| {
            interaction_rejected(format!(
                "plugin {plugin} is not mounted in app instance {instance_id}"
            ))
        })?;
        let handle = self
            .kernel
            .plugin_handle_in(instance.scope.id(), &plugin)
            .ok_or_else(|| {
                interaction_rejected(format!(
                    "plugin {plugin} has no live activation in app instance {instance_id}"
                ))
            })?;
        if handle.state() != PluginState::Active {
            return Err(interaction_rejected(format!(
                "plugin {plugin} is not active in app instance {instance_id}"
            )));
        }
        let generation = handle.generation();
        if factory
            .active_runtime_for_generation(generation)
            .filter(|runtime| runtime.plugin_id() == &plugin)
            .is_none()
        {
            return Err(interaction_rejected(format!(
                "plugin {plugin} generation {generation} is not active in app instance {instance_id}"
            )));
        }
        let expected_generation = activation_generation_token(generation);
        match context.activation_generation() {
            Some(token) if token == expected_generation => {}
            Some(_) => {
                return Err(interaction_rejected(format!(
                    "the caller context activation generation does not match the live activation of plugin {plugin} in app instance {instance_id}"
                )))
            }
            None => {
                return Err(interaction_rejected(format!(
                    "the caller context for plugin {plugin} in app instance {instance_id} is missing its activation generation binding"
                )))
            }
        }
        let subject = CapabilitySubject::new(
            app_package.clone(),
            instance.id.clone(),
            plugin.clone(),
            generation,
            instance.scope.id(),
        );
        let run_id = match context.run_id() {
            Some(run_id) if !run_id.is_empty() => {
                let run_id = RunId::from_name(KernelName::from_string(run_id.to_owned()));
                self.validate_run_interaction_binding(&instance, &plugin, &run_id)?;
                Some(run_id)
            }
            Some(_) => {
                return Err(interaction_rejected(
                    "an interaction run binding must not be empty",
                ))
            }
            None => None,
        };
        Ok((instance, subject, run_id))
    }

    /// Validates that an active `Running` run belongs to the instance and plugin.
    fn validate_run_interaction_binding(
        &self,
        instance: &AppInstance,
        plugin: &PluginId,
        run_id: &RunId,
    ) -> Result<(), RuntimeError> {
        let runs = lock(&self.runs);
        let record = runs.active.get(run_id.as_name()).ok_or_else(|| {
            interaction_rejected(format!("run {run_id} is not active in this runtime"))
        })?;
        if record.instance != *instance.id.as_name() {
            return Err(interaction_rejected(format!(
                "run {run_id} is owned by app instance {}, not {}",
                record.instance, instance.id
            )));
        }
        if record.plugin.as_str() != plugin.as_str()
            && !self.plugin_active_in_instance(instance.id.as_str(), plugin.as_str())
        {
            return Err(interaction_rejected(format!(
                "run {run_id} is owned by plugin {}, not {plugin}",
                record.plugin
            )));
        }
        if record.state != RunState::Running {
            return Err(interaction_rejected(format!(
                "run {run_id} is {} and does not accept interaction requests",
                record.state
            )));
        }
        if record.cancellation.is_cancelled() {
            return Err(interaction_rejected(format!(
                "run {run_id} is cancelling and does not accept interaction requests"
            )));
        }
        Ok(())
    }

    /// Validates one interaction binding against live runtime state.
    ///
    /// The binding is live only while the owning instance is live, its kernel
    /// scope is open, the exact plugin activation generation is still active
    /// in that scope and, when the request is run-bound, the run is still
    /// active `Running` and owned by that instance, either by the caller
    /// plugin or by the app package while the caller is an active app-private
    /// plugin of the same instance.
    fn validate_interaction_binding(
        &self,
        instance: &AppInstance,
        subject: &CapabilitySubject,
        run_id: Option<&RunId>,
    ) -> Result<(), RuntimeError> {
        if subject.instance_id() != &instance.id {
            return Err(interaction_rejected(format!(
                "the interaction request does not belong to app instance {}",
                instance.id
            )));
        }
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(interaction_rejected(format!(
                "app instance {} has stopped",
                instance.id
            )));
        }
        if subject.scope_id() != instance.scope.id() {
            return Err(interaction_rejected(format!(
                "the interaction request scope does not match app instance {}",
                instance.id
            )));
        }
        if subject.app_id() != instance.app_factory().package().id() {
            return Err(interaction_rejected(format!(
                "the interaction request app does not match app instance {}",
                instance.id
            )));
        }
        let plugin = subject.plugin_id();
        let generation = subject.generation();
        let handle = self
            .kernel
            .plugin_handle_in(instance.scope.id(), plugin)
            .ok_or_else(|| {
                interaction_rejected(format!(
                    "plugin {plugin} has no live activation for the interaction request"
                ))
            })?;
        if handle.state() != PluginState::Active || handle.generation() != generation {
            return Err(interaction_rejected(format!(
                "plugin {plugin} generation {generation} is not active for the interaction request"
            )));
        }
        let active = instance
            .package_factory(plugin)
            .and_then(|factory| factory.active_runtime_for_generation(generation))
            .filter(|runtime| runtime.plugin_id() == plugin)
            .is_some();
        if !active {
            return Err(interaction_rejected(format!(
                "plugin {plugin} generation {generation} is not active for the interaction request"
            )));
        }
        if let Some(run_id) = run_id {
            let runs = lock(&self.runs);
            let record = runs.active.get(run_id.as_name()).ok_or_else(|| {
                interaction_rejected(format!(
                    "run {run_id} bound to the interaction is no longer active"
                ))
            })?;
            if record.instance != *instance.id.as_name() {
                return Err(interaction_rejected(format!(
                    "run {run_id} bound to the interaction belongs to another app instance"
                )));
            }
            if record.plugin.as_str() != plugin.as_str()
                && !self.plugin_active_in_instance(instance.id.as_str(), plugin.as_str())
            {
                return Err(interaction_rejected(format!(
                    "run {run_id} bound to the interaction belongs to another plugin"
                )));
            }
            if record.state != RunState::Running || record.cancellation.is_cancelled() {
                return Err(interaction_rejected(format!(
                    "run {run_id} bound to the interaction is not running"
                )));
            }
        }
        Ok(())
    }

    /// Registers one pending interaction request bound to a live caller.
    ///
    /// Shared by [`RuntimeHandle::request_interaction`] and the Lua host
    /// approval dispatcher: the caller context supplies the app, instance,
    /// plugin and optional run identities, while generation and kernel scope
    /// are resolved from live runtime state. A cancellation, unload or stop
    /// racing with registration revokes the just-inserted entry so no stale
    /// pending authority survives a failed binding check.
    pub(crate) fn open_interaction(
        &self,
        context: &CallContext,
        prompt: InteractionPrompt,
    ) -> Result<InteractionHandle, RuntimeError> {
        let (instance, subject, run_id) = self.resolve_interaction_subject(context)?;
        let handle = instance.interactions.open(
            subject.clone(),
            run_id.clone(),
            prompt,
            &self.value_limits,
        )?;
        if let Err(error) = self.validate_interaction_binding(&instance, &subject, run_id.as_ref())
        {
            let _revoked = instance.interactions.revoke_request(
                &handle.request_id(),
                "the interaction request binding is no longer live",
            );
            return Err(error);
        }
        Ok(handle)
    }

    /// Validates one pending interaction binding against live runtime state.
    fn validate_pending_interaction(
        &self,
        instance: &AppInstance,
        pending: &PendingInteraction,
    ) -> Result<(), RuntimeError> {
        let request = pending.request();
        if request.instance_id() != &instance.id {
            return Err(interaction_rejected(format!(
                "the interaction request does not belong to app instance {}",
                instance.id
            )));
        }
        self.validate_interaction_binding(instance, request.subject(), request.run_id())
    }

    /// Returns whether `plugin` names a live committed activation in
    /// `instance`.
    ///
    /// A run is owned by the app instance and the package that started it.
    /// Private plugins mounted beside the app in the same instance may act on
    /// that app-owned run (for example a default-loop plugin consuming steer
    /// input or streaming a model call for the app run), so the run check
    /// accepts another plugin only when its activation is live and committed
    /// in that same instance. A foreign, unmounted, stale or stopped plugin
    /// stays rejected.
    fn plugin_active_in_instance(&self, instance: &str, plugin: &str) -> bool {
        let Some(instance) = lock(&self.instances).get(instance).cloned() else {
            return false;
        };
        if instance.is_stopped() || instance.scope.is_closed() {
            return false;
        }
        let plugin_id = PluginId::from_string(plugin.to_owned());
        let Some(factory) = instance.package_factory(&plugin_id) else {
            return false;
        };
        let Some(handle) = self
            .kernel
            .plugin_handle_in(instance.scope.id(), &plugin_id)
        else {
            return false;
        };
        if handle.state() != PluginState::Active {
            return false;
        }
        factory
            .active_runtime_for_generation(handle.generation())
            .is_some_and(|runtime| runtime.is_active() && runtime.plugin_id() == &plugin_id)
    }

    /// Returns whether an app instance is registered, live and not stopped.
    fn instance_live(&self, instance: &KernelName) -> bool {
        lock(&self.instances)
            .get(instance)
            .is_some_and(|instance| !instance.is_stopped() && !instance.scope.is_closed())
    }

    /// Revalidates the live app generation before inserting a run record.
    ///
    /// The caller holds the runs lock, so a concurrent stop's run scan either
    /// observes the inserted record and cancels it or this check sees the
    /// stopped or removed instance before any run record or durable `Running`
    /// fact exists. The same fence rejects a run whose app activation was
    /// replaced by a successful reload after the initial validation.
    fn run_start_generation_live(
        &self,
        instance: &AppInstance,
        app_plugin: &PluginId,
        generation: Generation,
        runtime: &Arc<LuaPackageRuntime>,
    ) -> Result<(), RuntimeError> {
        let registered = lock(&self.instances)
            .get(instance.id.as_name())
            .is_some_and(|current| std::ptr::eq(current.as_ref(), instance));
        if !registered || instance.is_stopped() || instance.scope.is_closed() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", instance.id),
            ));
        }
        let active = self
            .kernel
            .plugin_handle_in(instance.scope.id(), app_plugin)
            .is_some_and(|handle| {
                handle.state() == PluginState::Active && handle.generation() == generation
            })
            && runtime.is_active();
        if !active {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!(
                    "app instance {} has no active app package activation for generation {generation}",
                    instance.id
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn running_instance(
        &self,
        context: &CallContext,
    ) -> Result<Arc<AppInstance>, LuaHostError> {
        let id = context.instance_id().ok_or_else(|| {
            LuaHostError::new(
                freya_lua_host::LuaHostErrorCode::HostUnavailable,
                "a host capability call requires an app instance identity",
            )
        })?;
        let instance = lock(&self.instances).get(id).cloned().ok_or_else(|| {
            LuaHostError::new(
                freya_lua_host::LuaHostErrorCode::RealmClosed,
                "the app instance is not registered",
            )
        })?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(LuaHostError::new(
                freya_lua_host::LuaHostErrorCode::RealmClosed,
                "the app instance has stopped",
            ));
        }
        Ok(instance)
    }

    /// Resolves the live caller activation identified by a Rust-attached
    /// [`CallContext`].
    ///
    /// The app, instance, plugin, activation generation and kernel scope are
    /// assigned or validated from live runtime state; no value supplied by Lua
    /// is trusted beyond the identity strings the realm attached. The context
    /// must carry an opaque activation generation token matching the live
    /// published kernel generation, so a staged reload entry load or a stale
    /// old-generation callback is rejected with
    /// [`RuntimeErrorCode::CapabilityDenied`]. A missing or foreign identity, an
    /// app/instance mismatch, a stopped instance, a closed scope or an inactive
    /// plugin activation fails closed with the same code.
    pub(crate) fn resolve_caller_subject(
        &self,
        context: &CallContext,
    ) -> Result<(Arc<AppInstance>, CapabilitySubject), RuntimeError> {
        let binding = self.resolve_caller_binding(context)?;
        Ok((binding.instance, binding.subject))
    }

    /// Resolves the live caller binding for one structured diagnostic log
    /// record.
    ///
    /// A `freya.log` call is accepted while the Rust-attached context names a
    /// registered, live app instance, its mounted app or private plugin and an
    /// optional active run owned by that instance. Entry loading is accepted
    /// while the kernel activation is `Loading`; committed callbacks require
    /// `Active`. Missing, foreign, unknown, stopped, closed, unloading, failed
    /// or disposed bindings fail closed with [`RuntimeErrorCode::LogRejected`].
    /// The returned identity copies the validated Rust-owned context values
    /// only; Lua log fields never contribute caller metadata.
    pub(crate) fn resolve_log_caller(
        &self,
        context: &CallContext,
    ) -> Result<LogCaller, RuntimeError> {
        let app_id = context
            .app_id()
            .ok_or_else(|| log_rejected("a log call requires an application identity"))?;
        let instance_id = context
            .instance_id()
            .ok_or_else(|| log_rejected("a log call requires an app instance identity"))?;
        let plugin_name = context
            .plugin_id()
            .ok_or_else(|| log_rejected("a log call requires a plugin identity"))?;
        let instance = lock(&self.instances)
            .get(instance_id)
            .cloned()
            .ok_or_else(|| {
                log_rejected(format!(
                    "the caller app instance {instance_id} is not registered"
                ))
            })?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(log_rejected(format!(
                "app instance {instance_id} has stopped"
            )));
        }
        if instance.app_factory().package().id().as_str() != app_id {
            return Err(log_rejected(format!(
                "the caller app `{app_id}` does not own app instance {instance_id}"
            )));
        }
        let plugin_id = PluginId::from_string(plugin_name.to_owned());
        if instance.package_factory(&plugin_id).is_none() {
            return Err(log_rejected(format!(
                "plugin {plugin_id} is not mounted in app instance {instance_id}"
            )));
        }
        let handle = self
            .kernel
            .plugin_handle_in(instance.scope.id(), &plugin_id)
            .ok_or_else(|| {
                log_rejected(format!(
                    "plugin {plugin_id} has no live activation in app instance {instance_id}"
                ))
            })?;
        match handle.state() {
            PluginState::Loading | PluginState::Active => {}
            state => {
                return Err(log_rejected(format!(
                    "plugin {plugin_id} is {} in app instance {instance_id} and cannot emit diagnostics",
                    state.as_str()
                )));
            }
        }
        if let Some(run_id) = context.run_id() {
            let runs = lock(&self.runs);
            let record = runs.active.get(run_id).ok_or_else(|| {
                log_rejected(format!("run {run_id} is not active in this runtime"))
            })?;
            if record.instance.as_str() != instance.id.as_str() {
                return Err(log_rejected(format!(
                    "run {run_id} is not owned by app instance {instance_id}"
                )));
            }
        }
        Ok(LogCaller {
            app_id: Some(app_id.to_owned()),
            instance_id: Some(instance.id.as_str().to_owned()),
            run_id: context.run_id().map(str::to_owned),
            plugin_id: Some(plugin_name.to_owned()),
        })
    }

    /// Resolves the live activation subject of one mounted package in an app
    /// instance for host-only declaration and approval calls.
    ///
    /// A host addresses a package by app instance and package/plugin identity;
    /// the runtime assigns the app package identity, activation generation and
    /// kernel scope from live state. An unknown or stopped instance returns
    /// [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`]; an unmounted or inactive plugin
    /// fails closed with [`RuntimeErrorCode::CapabilityDenied`].
    pub(crate) fn resolve_plugin_subject(
        &self,
        instance_id: &AppInstanceId,
        plugin: impl Into<KernelName>,
    ) -> Result<(Arc<AppInstance>, CapabilitySubject), RuntimeError> {
        let instance = lock(&self.instances)
            .get(instance_id.as_name())
            .cloned()
            .ok_or_else(|| {
                RuntimeError::new(
                    RuntimeErrorCode::InstanceNotFound,
                    format!("app instance {instance_id} is not running"),
                )
            })?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        let plugin_id = PluginId::from_name(plugin.into());
        let factory = instance.package_factory(&plugin_id).ok_or_else(|| {
            capability_denied(format!(
                "plugin {plugin_id} is not mounted in app instance {instance_id}"
            ))
        })?;
        let handle = self
            .kernel
            .plugin_handle_in(instance.scope.id(), &plugin_id)
            .ok_or_else(|| {
                capability_denied(format!(
                    "plugin {plugin_id} has no live activation in app instance {instance_id}"
                ))
            })?;
        if handle.state() != PluginState::Active {
            return Err(capability_denied(format!(
                "plugin {plugin_id} is not active in app instance {instance_id}"
            )));
        }
        let generation = handle.generation();
        if factory
            .active_runtime_for_generation(generation)
            .filter(|runtime| runtime.plugin_id() == &plugin_id)
            .is_none()
        {
            return Err(capability_denied(format!(
                "plugin {plugin_id} generation {generation} is not active in app instance {instance_id}"
            )));
        }
        let subject = CapabilitySubject::new(
            instance.app_factory().package().id().clone(),
            instance.id.clone(),
            plugin_id,
            generation,
            instance.scope.id(),
        );
        Ok((instance, subject))
    }

    /// Finds the live app instance whose action table issued `token`.
    fn ui_action_instance(&self, token: UiActionToken) -> Option<Arc<AppInstance>> {
        let instances: Vec<Arc<AppInstance>> = lock(&self.instances).values().cloned().collect();
        instances
            .into_iter()
            .find(|instance| instance.ui.contains_action_token(token))
    }
}

/// The state of one running app instance.
pub(crate) struct AppInstance {
    pub(crate) id: AppInstanceId,
    pub(crate) scope: Scope,
    pub(crate) tool_source: Arc<LuaToolSource>,
    app_factory: Mutex<Arc<LuaPluginFactory>>,
    pub(crate) registry: Arc<Registry>,
    pub(crate) ui: Arc<UiCoordinator>,
    pub(crate) interactions: Arc<InteractionCoordinator>,
    pub(crate) jobs: Arc<JobCoordinator>,
    packages: Mutex<BTreeMap<PluginId, Arc<LuaPluginFactory>>>,
    mounted: Mutex<Vec<PluginId>>,
    blocked_realms: Arc<RealmBlockRegistry>,
    reload_lock: tokio::sync::Mutex<()>,
    stopped: AtomicBool,
    pub(crate) base_context: CallContext,
}

impl AppInstance {
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Returns the currently installed app package factory.
    pub(crate) fn app_factory(&self) -> Arc<LuaPluginFactory> {
        lock(&self.app_factory).clone()
    }

    /// Returns the app package identity of this instance.
    pub(crate) fn app_plugin_id(&self) -> PluginId {
        PluginId::from_name(self.app_factory().package().id().clone())
    }

    fn register_package(&self, factory: Arc<LuaPluginFactory>) {
        let plugin_id = factory.descriptor().id();
        let _previous = lock(&self.packages).insert(plugin_id, factory);
    }

    fn replace_package(&self, plugin_id: &PluginId, factory: Arc<LuaPluginFactory>, is_app: bool) {
        let _previous = lock(&self.packages).insert(plugin_id.clone(), Arc::clone(&factory));
        if is_app {
            *lock(&self.app_factory) = factory;
        }
    }

    pub(crate) fn package_factory(&self, plugin_id: &PluginId) -> Option<Arc<LuaPluginFactory>> {
        lock(&self.packages).get(plugin_id).cloned()
    }

    /// Snapshots the mounted package identity and declarations of this
    /// instance for reload dependency validation.
    fn package_snapshot(&self) -> BTreeMap<PluginId, LuaPackage> {
        lock(&self.packages)
            .iter()
            .map(|(plugin_id, factory)| (plugin_id.clone(), factory.package().clone()))
            .collect()
    }

    /// Marks one plugin realm as blocked in a synchronous cross-realm wait.
    ///
    /// While the realm owner thread waits for a cross-realm service,
    /// prompt-section or backend-hook callback, another callback must not be
    /// enqueued onto that same blocked realm: that would deadlock both owner
    /// threads. The returned guard clears the mark on drop, including the
    /// error, cancellation and panic paths.
    ///
    /// Atomically rejects a cross-realm wait whose target is blocked and
    /// marks `executing` as blocked when no target conflicts.
    ///
    /// Checking every target and inserting the caller mark under one registry
    /// lock prevents two realms from both passing the check and then parking
    /// on each other's callback.
    pub(crate) fn try_block_realm(
        &self,
        executing: &PluginId,
        targets: &[PluginId],
    ) -> Result<BlockedRealmGuard, PluginId> {
        self.blocked_realms.try_block(executing, targets)
    }

    /// Returns whether `plugin_id` is currently blocked in a synchronous
    /// cross-realm wait.
    pub(crate) fn realm_is_blocked(&self, plugin_id: &PluginId) -> bool {
        self.blocked_realms.is_blocked(plugin_id)
    }

    /// Returns every active package runtime mounted in this instance.
    ///
    /// A package factory contributes only its newest committed generation;
    /// staged, revoked, failed or stopped runtimes are filtered out so
    /// prompt-section and backend-hook collection never sees an uncommitted
    /// or stale generation.
    pub(crate) fn active_package_runtimes(&self) -> Vec<(PluginId, Arc<LuaPackageRuntime>)> {
        let factories: Vec<(PluginId, Arc<LuaPluginFactory>)> = lock(&self.packages)
            .iter()
            .map(|(plugin_id, factory)| (plugin_id.clone(), Arc::clone(factory)))
            .collect();
        factories
            .into_iter()
            .filter_map(|(plugin_id, factory)| {
                factory
                    .package_runtime()
                    .filter(|runtime| runtime.is_active())
                    .map(|runtime| (plugin_id, runtime))
            })
            .collect()
    }

    pub(crate) fn plugin_for_generation(&self, generation: Generation) -> Option<PluginId> {
        let packages = lock(&self.packages);
        packages.iter().find_map(|(plugin_id, factory)| {
            factory
                .active_runtime_for_generation(generation)
                .map(|_runtime| plugin_id.clone())
        })
    }

    fn authorize_ui_action(&self, token: UiActionToken) -> Result<UiActionBinding, RuntimeError> {
        self.ui.authorize_action(token)
    }

    fn mark_stopped(&self) {
        self.stopped.store(true, Ordering::Release);
        self.ui.close();
        let _revoked = self
            .interactions
            .close("the app instance stopped or was aborted");
        self.jobs.close("the app instance stopped or was aborted");
    }

    fn clear_ui_state(&self) {
        self.mark_stopped();
        lock(&self.packages).clear();
    }
}

impl Drop for AppInstance {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.jobs.close("the app instance was dropped");
    }
}

/// Shared blocked-realm marks for one app instance.
///
/// Every package factory and Lua package runtime in an instance shares this
/// registry so synchronous cross-realm waits in the dispatcher and event
/// callback dispatch in the Lua plugin adapter observe the same marks.
pub(crate) struct RealmBlockRegistry {
    blocked: Mutex<BTreeSet<PluginId>>,
}

impl RealmBlockRegistry {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            blocked: Mutex::new(BTreeSet::new()),
        })
    }

    pub(crate) fn try_block(
        self: &Arc<Self>,
        executing: &PluginId,
        targets: &[PluginId],
    ) -> Result<BlockedRealmGuard, PluginId> {
        let mut blocked = lock(&self.blocked);
        if let Some(target) = targets.iter().find(|target| blocked.contains(*target)) {
            return Err(target.clone());
        }
        let _inserted = blocked.insert(executing.clone());
        Ok(BlockedRealmGuard {
            registry: Arc::clone(self),
            plugin_id: executing.clone(),
        })
    }

    pub(crate) fn is_blocked(&self, plugin_id: &PluginId) -> bool {
        lock(&self.blocked).contains(plugin_id)
    }
}

/// Clears one blocked-realm mark when a synchronous cross-realm wait returns.
pub(crate) struct BlockedRealmGuard {
    registry: Arc<RealmBlockRegistry>,
    plugin_id: PluginId,
}

impl Drop for BlockedRealmGuard {
    fn drop(&mut self) {
        let _removed = lock(&self.registry.blocked).remove(&self.plugin_id);
    }
}

/// The final state of one run.
pub struct RunOutcome {
    run: RunId,
    instance: AppInstanceId,
    value: HostValue,
}

impl RunOutcome {
    /// Returns the run identity.
    pub fn run(&self) -> &RunId {
        &self.run
    }

    /// Returns the app instance identity.
    pub fn instance(&self) -> &AppInstanceId {
        &self.instance
    }

    /// Returns the value the Lua command produced.
    pub fn value(&self) -> &HostValue {
        &self.value
    }
}

/// A run that has been started and can be awaited or cancelled.
///
/// Dropping a live handle without waiting cancels the run, appends
/// `State(Cancelling)` and `State(Cancelled)` to its transient event stream and
/// removes the active run record; the closed stream remains readable through
/// [`RuntimeHandle::subscribe_run_events`] while retained.
pub struct RunHandle {
    id: RunId,
    future: Option<RunFuture>,
    guard: Option<RunGuard>,
}

impl RunHandle {
    /// Returns the run identity.
    pub fn id(&self) -> &RunId {
        &self.id
    }

    /// Cancels the run, appends `State(Cancelling)` to its transient stream
    /// when it was `Running`, clears queued steer input and wakes its host
    /// waits. Cancelling an already cancelling run is idempotent.
    pub fn cancel(&self) {
        if let Some(guard) = &self.guard {
            guard.cancel();
        }
    }

    /// Waits for the run result and emits the matching terminal run event.
    ///
    /// A normal result emits `State(Completed)`, a cancelled result emits
    /// `State(Cancelled)` and any other error emits `State(Failed)`; the
    /// terminal event receives the final sequence and closes the run's event
    /// stream before this future resolves. Dropping this future cancels the
    /// run, emits `State(Cancelled)` through the run guard and removes it from
    /// the active table. A late Lua result is discarded rather than published.
    pub async fn wait(mut self) -> Result<RunOutcome, RuntimeError> {
        let future = match self.future.take() {
            Some(future) => future,
            None => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::RunNotFound,
                    "the run future was already consumed",
                ));
            }
        };
        let mut guard = match self.guard.take() {
            Some(guard) => guard,
            None => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::RunNotFound,
                    "the run guard was already consumed",
                ));
            }
        };
        let run = guard.run.clone();
        let result = future.await;
        let terminal = match &result {
            Ok(_) => RunState::Completed,
            Err(error) if error.code() == RuntimeErrorCode::RunCancelled => RunState::Cancelled,
            Err(_) => RunState::Failed,
        };
        guard.state.finish_run(&run, terminal);
        guard.disarm();
        result
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        if let Some(guard) = &self.guard {
            guard.cancel();
        }
    }
}

struct RunGuard {
    state: Arc<RuntimeState>,
    run: KernelName,
    cancellation: Cancellation,
    armed: bool,
}

impl RunGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn cancel(&self) {
        if !self.state.cancel_active_run(&self.run) {
            self.cancellation.cancel();
        }
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancel();
            self.state.finish_run(&self.run, RunState::Cancelled);
        }
    }
}

/// Rejects a manifest-bound package whose role cannot be mounted in the
/// requested assembly position.
///
/// Only an `app` package may start an app instance, and only a `plugin`
/// package may be mounted beside it as an app-private plugin. Skill packages
/// stay metadata-only until a skill runtime exists; inline test packages
/// without a bound manifest keep the existing caller-defined role.
fn ensure_app_assembly_kinds(app: &LuaPackage, plugins: &[LuaPackage]) -> Result<(), RuntimeError> {
    if let Some(kind) = app.kind() {
        if !kind.is_launchable() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::PackageNotLaunchable,
                format!(
                    "the app assembly package `{}` has kind `{kind}`; only `app` packages are launchable",
                    app.id().as_str()
                ),
            ));
        }
    }
    for plugin in plugins {
        if let Some(kind) = plugin.kind() {
            if kind != PackageKind::Plugin {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::PackageNotLaunchable,
                    format!(
                        "the package `{}` has kind `{kind}` and cannot be mounted as an app-private plugin",
                        plugin.id().as_str()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Rejects an app assembly that requests anything but the default App Managed
/// Lua trust mode.
///
/// [`RuntimeHandle::start_app`] mounts application and app-private plugin
/// packages, so those realms must stay App Managed. A Host Trusted package is
/// a host composition decision made through an explicit [`LuaPluginFactory`];
/// an unsupported mode fails closed instead of downgrading.
fn ensure_app_assembly_is_app_managed(
    app: &LuaPackage,
    plugins: &[LuaPackage],
) -> Result<(), RuntimeError> {
    for package in std::iter::once(app).chain(plugins.iter()) {
        let trust_mode = package.trust_mode();
        trust_mode.ensure_enforceable().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        if trust_mode != RealmTrustMode::AppManaged {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                format!(
                    "the app assembly package `{}` requests the `{}` Lua trust mode; start_app mounts only App Managed packages and a Host Trusted package must be mounted explicitly as a host plugin",
                    package.id().as_str(),
                    trust_mode.as_str()
                ),
            ));
        }
    }
    Ok(())
}

/// The position one runtime reload replaces inside an app instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadPosition {
    App,
    Plugin,
}

impl ReloadPosition {
    const fn role_label(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Plugin => "plugin",
        }
    }
}

/// Rejects a replacement package that cannot occupy the requested position.
fn validate_reload_role(
    package: &LuaPackage,
    position: ReloadPosition,
) -> Result<(), RuntimeError> {
    match position {
        ReloadPosition::App => {
            if let Some(kind) = package.kind() {
                if !kind.is_launchable() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::PackageNotLaunchable,
                        format!(
                            "the app reload package `{}` has kind `{kind}`; only `app` packages are launchable",
                            package.id().as_str()
                        ),
                    ));
                }
            }
        }
        ReloadPosition::Plugin => {
            if let Some(kind) = package.kind() {
                if kind != PackageKind::Plugin {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::PackageNotLaunchable,
                        format!(
                            "the package `{}` has kind `{kind}` and cannot be reloaded as an app-private plugin",
                            package.id().as_str()
                        ),
                    ));
                }
            }
        }
    }
    ensure_app_assembly_is_app_managed(package, &[])?;
    Ok(())
}

/// Validates the replacement package against the mounted instance dependency
/// contract before any kernel operation or map update runs.
///
/// The check rejects duplicate service providers, missing required providers,
/// self dependencies, required-service cycles and a replacement that drops a
/// service still required by the app or another private plugin. A failed check
/// leaves the current generation serving untouched.
fn validate_reload_dependencies(
    instance: &AppInstance,
    position: ReloadPosition,
    target_id: &PluginId,
    old_package: &LuaPackage,
    new_package: &LuaPackage,
) -> Result<(), RuntimeError> {
    let mut packages = instance.package_snapshot();
    let _previous = packages.insert(target_id.clone(), new_package.clone());
    if packages.is_empty() {
        return Err(reload_rejected(format!(
            "app instance {} has no mounted packages to validate against",
            instance.id
        )));
    }
    let mut providers: BTreeMap<KernelName, PluginId> = BTreeMap::new();
    for (plugin_id, package) in &packages {
        for service in package.provides() {
            if let Some(existing) = providers.insert(service.clone(), plugin_id.clone()) {
                if existing != *plugin_id {
                    return Err(reload_rejected(format!(
                        "the service `{service}` would be provided by both package `{existing}` and package `{plugin_id}`"
                    )));
                }
            }
        }
    }
    for (plugin_id, package) in &packages {
        for required in package.requires() {
            let provider = providers.get(required).ok_or_else(|| {
                reload_rejected(format!(
                    "the package `{plugin_id}` requires the service `{required}` that no mounted package provides"
                ))
            })?;
            if provider == plugin_id {
                return Err(reload_rejected(format!(
                    "the package `{plugin_id}` requires the service `{required}` that it provides itself"
                )));
            }
        }
    }
    let mut edges: BTreeMap<PluginId, BTreeSet<PluginId>> = BTreeMap::new();
    for (plugin_id, package) in &packages {
        for required in package.requires() {
            if let Some(provider) = providers.get(required) {
                let _inserted = edges
                    .entry(plugin_id.clone())
                    .or_default()
                    .insert(provider.clone());
            }
        }
    }
    if has_dependency_cycle(&packages, &edges) {
        return Err(reload_rejected(
            "the reload would create a required-service cycle between mounted packages",
        ));
    }
    for (plugin_id, package) in &packages {
        if plugin_id == target_id {
            continue;
        }
        for required in package.requires() {
            if old_package.provides().contains(required)
                && !new_package.provides().contains(required)
            {
                return Err(reload_rejected(format!(
                    "the package `{plugin_id}` requires the service `{required}` that the reloaded {} package `{target_id}` would stop providing",
                    position.role_label()
                )));
            }
        }
    }
    Ok(())
}

fn has_dependency_cycle(
    packages: &BTreeMap<PluginId, LuaPackage>,
    edges: &BTreeMap<PluginId, BTreeSet<PluginId>>,
) -> bool {
    fn visit(
        node: &PluginId,
        edges: &BTreeMap<PluginId, BTreeSet<PluginId>>,
        visiting: &mut BTreeSet<PluginId>,
        visited: &mut BTreeSet<PluginId>,
    ) -> bool {
        if visited.contains(node) {
            return false;
        }
        if !visiting.insert(node.clone()) {
            return true;
        }
        if let Some(next) = edges.get(node) {
            for adjacent in next {
                if visit(adjacent, edges, visiting, visited) {
                    return true;
                }
            }
        }
        let _removed = visiting.remove(node);
        let _inserted = visited.insert(node.clone());
        false
    }
    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    for package_id in packages.keys() {
        if visit(package_id, edges, &mut visiting, &mut visited) {
            return true;
        }
    }
    false
}

fn reload_rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ReloadRejected, message)
}

fn reload_pending_error(instance: &AppInstance, package_id: &KernelName) -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorCode::ReloadPending,
        format!(
            "a reload is already in progress for package `{}` in app instance {}",
            instance.id, package_id
        ),
    )
}

/// Maps a kernel reload failure to a stable runtime error without changing the
/// serving generation.
fn reload_error(instance: &AppInstance, error: KernelError) -> RuntimeError {
    match &error {
        KernelError::ReloadAlreadyPending { .. } => RuntimeError::new(
            RuntimeErrorCode::ReloadPending,
            format!(
                "a reload is already pending in app instance {}: {error}",
                instance.id
            ),
        ),
        KernelError::OperationCancelled { .. } if instance.is_stopped() => {
            instance_stopped(instance)
        }
        KernelError::OperationCancelled { .. } => RuntimeError::new(
            RuntimeErrorCode::Cancelled,
            format!("the reload was cancelled: {error}"),
        ),
        KernelError::PluginLoadFailed { plugin, source, .. } => match source.as_ref() {
            KernelError::AdapterFailed {
                adapter,
                code,
                message,
            } if *adapter == RUNTIME_UI_ADAPTER
                && (*code == UI_SLOT_UNAUTHORIZED_CODE
                    || *code == UI_CONTRIBUTION_DUPLICATE_CODE) => RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                format!("{code}: {message}"),
            ),
            KernelError::AdapterFailed {
                adapter,
                code,
                message,
            } if *adapter == LUA_HOST_ADAPTER || *adapter == RUNTIME_UI_ADAPTER => {
                RuntimeError::new(
                    RuntimeErrorCode::LuaFailed,
                    format!(
                        "the reload of package `{plugin}` failed through adapter `{adapter}`: [{code}] {message}"
                    ),
                )
            }
            KernelError::DependencyCycle { .. }
            | KernelError::SelfDependency { .. }
            | KernelError::DuplicateService { .. }
            | KernelError::ProvideNotDeclared { .. }
            | KernelError::UndeclaredService { .. } => {
                RuntimeError::new(RuntimeErrorCode::ReloadRejected, error.to_string())
            }
            _ => RuntimeError::new(RuntimeErrorCode::KernelFailed, error.to_string()),
        },
        KernelError::DependencyCycle { .. }
        | KernelError::SelfDependency { .. }
        | KernelError::DuplicateService { .. }
        | KernelError::ProvideNotDeclared { .. }
        | KernelError::UndeclaredService { .. } => {
            RuntimeError::new(RuntimeErrorCode::ReloadRejected, error.to_string())
        }
        _ => error.into(),
    }
}

/// Orders packages so a provider is mounted before a package that requires it.
///
/// A required name that no package in this assembly provides is left for the
/// target scope, so it does not affect the order. A cycle between packages is
/// rejected before any scope or plugin is created; the kernel would otherwise
/// leave the first mount waiting forever.
fn order_packages(
    app: LuaPackage,
    plugins: Vec<LuaPackage>,
) -> Result<Vec<(LuaPackage, bool)>, RuntimeError> {
    let mut remaining = Vec::with_capacity(plugins.len() + 1);
    remaining.push((app, true));
    remaining.extend(plugins.into_iter().map(|package| (package, false)));
    let mut ordered = Vec::with_capacity(remaining.len());
    let mut available = std::collections::BTreeSet::new();
    while !remaining.is_empty() {
        let selected = remaining
            .iter()
            .enumerate()
            .find_map(|(index, (package, _))| {
                let satisfied = package.requires().iter().all(|required| {
                    available.contains(required)
                        || !remaining
                            .iter()
                            .enumerate()
                            .any(|(other_index, (other, _))| {
                                other_index != index && other.provides().contains(required)
                            })
                });
                satisfied.then_some(index)
            });
        let index = selected.ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "the app package assembly contains a required-service cycle",
            )
        })?;
        let (package, is_app) = remaining.remove(index);
        for provided in package.provides() {
            let _inserted = available.insert(provided.clone());
        }
        ordered.push((package, is_app));
    }
    Ok(ordered)
}

/// What one [`RuntimeHandle::stop_app`] removed.
pub struct AppStopReport {
    scope_closed: bool,
    remaining_tools: usize,
}

impl AppStopReport {
    /// Returns whether the app scope is closed.
    pub fn scope_closed(&self) -> bool {
        self.scope_closed
    }

    /// Returns how many tools the refreshed registry still lists.
    pub fn remaining_tools(&self) -> usize {
        self.remaining_tools
    }
}

/// What one successful [`RuntimeHandle`] package reload replaced.
///
/// The returned value is owned and carries only identities and versions: it
/// exposes no kernel, Lua realm, scope or frontend handle. A failed reload
/// returns a structured [`RuntimeError`] instead and leaves the previous
/// generation serving.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadOutcome {
    instance: AppInstanceId,
    plugin_id: PluginId,
    app: bool,
    previous_version: PluginVersion,
    version: PluginVersion,
    previous_generation: Generation,
    generation: Generation,
    drain_clean: bool,
}

impl ReloadOutcome {
    /// Returns the app instance whose package was reloaded.
    pub fn instance(&self) -> &AppInstanceId {
        &self.instance
    }

    /// Returns the reloaded package identity.
    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    /// Returns whether the reloaded package is the app package rather than a
    /// private plugin.
    pub const fn is_app(&self) -> bool {
        self.app
    }

    /// Returns the package version before the reload.
    pub fn previous_version(&self) -> &PluginVersion {
        &self.previous_version
    }

    /// Returns the package version committed by the reload.
    pub fn version(&self) -> &PluginVersion {
        &self.version
    }

    /// Returns the activation generation the reload replaced.
    pub const fn previous_generation(&self) -> Generation {
        self.previous_generation
    }

    /// Returns the activation generation committed by the reload.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns whether every old-generation effect cleanup reported success.
    ///
    /// A cleanup failure is reported by the kernel's drain report and never
    /// rolls back the committed replacement; a false value means host or plugin
    /// cleanup diagnostics were recorded while the new generation still serves.
    pub const fn drain_clean(&self) -> bool {
        self.drain_clean
    }
}

/// Removes an app instance whose [`RuntimeHandle::start_app`] future was
/// dropped before it finished mounting.
///
/// The guard runs the synchronous part of [`RuntimeHandle::abort_start`]: mark
/// the instance stopped, remove it from the active table, revoke its tools and
/// close its scope. Closing the scope runs the kernel close hook, which removes
/// every plugin record and revokes its effects synchronously, so an abandoned
/// mount leaves no instance, plugin record or open scope behind. Effects whose
/// cleanup needs an await stay in the kernel's pending drains for the next
/// [`Kernel::drain_pending`](freya_kernel::Kernel::drain_pending).
struct StartGuard {
    state: Arc<RuntimeState>,
    instance: Arc<AppInstance>,
    armed: bool,
}

impl StartGuard {
    fn new(state: Arc<RuntimeState>, instance: Arc<AppInstance>) -> Self {
        Self {
            state,
            instance,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _removed = lock(&self.state.instances).remove(self.instance.id.as_name());
        let _revoked = self.state.capabilities.revoke_instance(&self.instance.id);
        let _closed = self
            .state
            .capabilities
            .revoke_scope(self.instance.scope.id());
        let app_id = self
            .instance
            .app_factory()
            .package()
            .id()
            .as_str()
            .to_owned();
        // Drop cannot report a cleanup failure; revocation above already
        // removed every issued storage, network and process access and the
        // backend stops discard per-instance state fail-closed.
        let _stopped = self.state.storage.stop_instance(&app_id, &self.instance.id);
        let _stopped = self.state.network.stop_instance(&app_id, &self.instance.id);
        let _stopped = self.state.process.stop_instance(&app_id, &self.instance.id);
        self.instance.clear_ui_state();
        self.instance.tool_source.revoke_all();
        self.instance.scope.close();
    }
}

impl RuntimeHandle {
    /// Starts one app and its private plugin packages.
    ///
    /// A package that provides a required service is mounted before the
    /// package that requires it; otherwise the supplied order is kept. A
    /// required-service cycle between the packages is rejected before any
    /// scope is created. A failure unmounts every package started so far and
    /// closes the app scope.
    ///
    /// Each activation's staged views are claimed before return under the
    /// closed slot policy: app packages may use `main`, `sidebar`, `panel` and
    /// `status`, while private plugin packages may not claim `main`. A
    /// duplicate contribution id across packages or activations is rejected
    /// instead of overwriting. A policy rejection rolls back the whole mount
    /// with [`RuntimeErrorCode::InvalidArgument`] carrying the stable
    /// `UI_SLOT_UNAUTHORIZED` or `UI_CONTRIBUTION_DUPLICATE` code. Every
    /// committed view is rendered on its realm owner thread and published
    /// before this future resolves; a failed or invalid initial view records a
    /// diagnostic and publishes nothing for that contribution.
    ///
    /// A manifest-bound package must match its assembly position: the app
    /// package must be an `app` package and every private plugin package must
    /// be a `plugin` package. A plugin or skill package passed as the app, or
    /// a skill or app package passed as a private plugin, is rejected before
    /// any scope or plugin is created with
    /// [`RuntimeErrorCode::PackageNotLaunchable`]. Inline packages without a
    /// bound manifest keep the caller-defined role.
    ///
    /// The app package and every private plugin package must keep the default
    /// [`RealmTrustMode::AppManaged`] trust mode. A package explicitly
    /// designated [`RealmTrustMode::HostTrusted`] is rejected before any scope
    /// or plugin is created with [`RuntimeErrorCode::InvalidArgument`]; only a
    /// host composition that mounts an explicit [`LuaPluginFactory`] may start
    /// a Host Trusted realm.
    ///
    /// Dropping this future before it completes removes the half-started
    /// instance synchronously: its plugins are revoked, its scope is closed and
    /// its tools are no longer listed. No caller receives an instance identity
    /// for that abandoned mount.
    pub async fn start_app(
        &self,
        app: LuaPackage,
        plugins: Vec<LuaPackage>,
    ) -> Result<AppInstanceId, RuntimeError> {
        app.validate().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        ensure_app_assembly_kinds(&app, &plugins)?;
        ensure_app_assembly_is_app_managed(&app, &plugins)?;
        let app_id = app.id().clone();
        let ordered = order_packages(app, plugins)?;
        let state = Arc::clone(&self.inner.state);
        let id = state.allocate_instance();
        let scope = state
            .kernel
            .scope()
            .create_child(ScopeVisibility::Inherit)?;
        let tool_source = Arc::new(LuaToolSource::new(format!("{}.tools", app_id.as_str())));
        let mut registry = Registry::new();
        registry.add_source(Arc::clone(&tool_source) as Arc<dyn purr_kit::tool::Source>);
        let registry = Arc::new(registry);
        let base_context = CallContext::new()
            .with_app(app_id.as_str())
            .with_instance(id.as_str());
        let app_package = ordered
            .iter()
            .find(|(_, is_app)| *is_app)
            .map(|(package, _)| package.clone())
            .ok_or_else(|| {
                RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    "the app package assembly has no app package",
                )
            })?;
        let blocked_realms = RealmBlockRegistry::new();
        let ui = Arc::new(UiCoordinator::new(id.clone()));
        let interactions = Arc::new(InteractionCoordinator::new(
            id.clone(),
            app_id.clone(),
            scope.id(),
            state.interaction_capacity,
        ));
        let jobs = Arc::new(JobCoordinator::new(
            id.clone(),
            app_id.clone(),
            scope.id(),
            state.job_limits,
            state.value_limits,
            Arc::clone(&state.event_log),
        ));
        let app_factory = Arc::new(
            LuaPluginFactory::new(Arc::new(self.inner.lua_host.clone()), app_package)
                .with_tool_source(Arc::clone(&tool_source))
                .with_context(base_context.clone())
                .with_ui_coordinator(Arc::clone(&ui), LuaPackageRole::App)
                .with_interaction_coordinator(Arc::clone(&interactions))
                .with_job_coordinator(Arc::clone(&jobs))
                .with_capability_authority(Arc::clone(&state.capabilities))
                .with_realm_blocks(Arc::clone(&blocked_realms)),
        );
        let instance = Arc::new(AppInstance {
            id: id.clone(),
            scope,
            tool_source,
            app_factory: Mutex::new(app_factory),
            registry,
            ui,
            interactions,
            jobs,
            packages: Mutex::new(BTreeMap::new()),
            mounted: Mutex::new(Vec::new()),
            blocked_realms,
            reload_lock: tokio::sync::Mutex::new(()),
            stopped: AtomicBool::new(false),
            base_context,
        });
        {
            let mut instances = lock(&state.instances);
            let _previous = instances.insert(instance.id.as_name().clone(), Arc::clone(&instance));
        }
        let mut guard = StartGuard::new(Arc::clone(&state), Arc::clone(&instance));

        for (package, is_app) in ordered {
            let factory: Arc<LuaPluginFactory> = if is_app {
                instance.app_factory()
            } else {
                Arc::new(
                    LuaPluginFactory::new(Arc::new(self.inner.lua_host.clone()), package)
                        .with_tool_source(Arc::clone(&instance.tool_source))
                        .with_context(instance.base_context.clone())
                        .with_ui_coordinator(
                            Arc::clone(&instance.ui),
                            LuaPackageRole::PrivatePlugin,
                        )
                        .with_interaction_coordinator(Arc::clone(&instance.interactions))
                        .with_job_coordinator(Arc::clone(&instance.jobs))
                        .with_capability_authority(Arc::clone(&state.capabilities))
                        .with_realm_blocks(Arc::clone(&instance.blocked_realms)),
                )
            };
            instance.register_package(Arc::clone(&factory));
            let mount_factory: Arc<dyn PluginFactory> = factory;
            match self
                .inner
                .state
                .kernel
                .mount_in(instance.scope.id(), mount_factory)
                .await
            {
                Ok(handle) => lock(&instance.mounted).push(handle.plugin()),
                Err(error) => {
                    self.abort_start(&instance).await;
                    guard.disarm();
                    return Err(start_error(error));
                }
            }
        }

        let _refresh = instance.registry.refresh().await;
        let epoch = instance.ui.commit_claims();
        if let Err(error) = spawn_render_actor(&self.inner.state, &instance) {
            self.abort_start(&instance).await;
            guard.disarm();
            return Err(error);
        }
        instance.ui.request_drain();
        if let Err(error) = instance.ui.wait_settled(epoch).await {
            self.abort_start(&instance).await;
            guard.disarm();
            return Err(error);
        }
        guard.disarm();
        Ok(id)
    }

    async fn abort_start(&self, instance: &Arc<AppInstance>) {
        let _removed = lock(&self.inner.state.instances).remove(instance.id.as_name());
        let _revoked = self.inner.state.capabilities.revoke_instance(&instance.id);
        let _closed = self
            .inner
            .state
            .capabilities
            .revoke_scope(instance.scope.id());
        let app_id = instance.app_factory().package().id().as_str().to_owned();
        // The start failure or abort is already being reported; capability
        // revocation happened above and backend stop cleanup errors stay
        // fail-closed without masking the original failure.
        let _stopped = self
            .inner
            .state
            .storage
            .stop_instance(&app_id, &instance.id);
        let _stopped = self
            .inner
            .state
            .network
            .stop_instance(&app_id, &instance.id);
        let _stopped = self
            .inner
            .state
            .process
            .stop_instance(&app_id, &instance.id);
        instance.clear_ui_state();
        let plugins = std::mem::take(&mut *lock(&instance.mounted));
        for plugin in plugins.into_iter().rev() {
            let _unloaded = self
                .inner
                .state
                .kernel
                .unload_in(instance.scope.id(), plugin)
                .await;
        }
        instance.tool_source.revoke_all();
        instance.scope.close();
        let _drained = self.inner.state.kernel.drain_pending().await;
        let _refresh = instance.registry.refresh().await;
    }

    /// Stops an app instance and removes its services, tools and events.
    ///
    /// Every active run owned by the instance is cancelled first, which appends
    /// `State(Cancelling)` to its transient run event stream, clears queued
    /// steer input and rejects later steers and events. The terminal
    /// `State(Cancelled)` event is emitted and the stream closes when the run
    /// finishes or its handle is dropped.
    pub async fn stop_app(&self, id: &AppInstanceId) -> Result<AppStopReport, RuntimeError> {
        let instance = {
            let mut instances = lock(&self.inner.state.instances);
            instances.remove(id.as_name())
        };
        let instance = instance.ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::InstanceNotFound,
                format!("app instance {id} is not running"),
            )
        })?;
        let _revoked = self.inner.state.capabilities.revoke_instance(&instance.id);
        let _closed = self
            .inner
            .state
            .capabilities
            .revoke_scope(instance.scope.id());
        let app_id = instance.app_factory().package().id().as_str().to_owned();
        let storage_error = self
            .inner
            .state
            .storage
            .stop_instance(&app_id, &instance.id)
            .err();
        let network_error = self
            .inner
            .state
            .network
            .stop_instance(&app_id, &instance.id)
            .err();
        let process_error = self
            .inner
            .state
            .process
            .stop_instance(&app_id, &instance.id)
            .err();
        instance.clear_ui_state();
        {
            let mut runs = lock(&self.inner.state.runs);
            for record in runs.active.values_mut() {
                if record.instance == *instance.id.as_name() {
                    record.cancel(&self.inner.state.event_log);
                }
            }
        }
        let plugins = std::mem::take(&mut *lock(&instance.mounted));
        let mut first_error = storage_error.or(network_error).or(process_error);
        for plugin in plugins.into_iter().rev() {
            match self
                .inner
                .state
                .kernel
                .unload_in(instance.scope.id(), plugin)
                .await
            {
                Ok(_report) => {}
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error.into());
                    }
                }
            }
        }
        instance.tool_source.revoke_all();
        instance.scope.close();
        let _drained = self.inner.state.kernel.drain_pending().await;
        let _refresh = instance.registry.refresh().await;
        let report = AppStopReport {
            scope_closed: instance.scope.is_closed(),
            remaining_tools: instance.registry.definitions().len(),
        };
        match first_error {
            Some(error) => Err(error),
            None => Ok(report),
        }
    }

    /// Hot reloads the app package of one running app instance.
    ///
    /// This host-only entry point replaces the app package activation with a
    /// fresh generation built from `package`. The package must keep the app
    /// package identity of `instance`, keep kind `app` when it carries a
    /// manifest and keep the default [`RealmTrustMode::AppManaged`] trust mode;
    /// its version may change or stay the same. The app instance identity,
    /// kernel scope, private plugin activations and app-managed state
    /// (settings, durable event log, store) stay in place; Lua realms and
    /// module caches are new, so Lua memory is not preserved across a reload.
    ///
    /// Before the kernel replaces the generation the runtime validates the
    /// replacement dependency contract against the mounted private plugins:
    /// duplicate providers, missing required services, self dependencies,
    /// required-service cycles and dropping a service a private plugin still
    /// requires are rejected with [`RuntimeErrorCode::ReloadRejected`] before
    /// any state changes. The kernel prepares the new activation while the old
    /// generation still serves, and after publication succeeds the runtime
    /// cancels active app runs bound to the replaced generation at that commit
    /// boundary, before the old activation drains (their waiters observe
    /// [`RuntimeErrorCode::RunCancelled`] and pending interactions bound to the
    /// run are revoked), so an old realm callback cannot hold the drain
    /// indefinitely. A failed or cancelled reload never reaches that boundary:
    /// old-generation active runs and queued steer input stay untouched.
    ///
    /// Publication switches registrations, tools, events, prompt
    /// sections, hooks, UI claims, action tokens and assets atomically; the
    /// old generation's effects are drained so old jobs, interactions,
    /// capabilities, local UI assets and renders are revoked or discarded.
    /// Failed loads keep the old generation active and serving, and a failed
    /// staged rollback revokes only its own activation generation. Reloading
    /// while another reload of the instance is in flight fails closed with
    /// [`RuntimeErrorCode::ReloadPending`]. On success the committed reload is
    /// recorded as a bounded `workflow_transition` fact on the instance's
    /// `instance:packages` durable stream (best effort, as for job facts).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`] for an unknown or stopped
    /// instance, [`RuntimeErrorCode::ReloadPending`] for a concurrent reload,
    /// [`RuntimeErrorCode::ReloadRejected`] for an identity or dependency
    /// rejection, [`RuntimeErrorCode::PackageNotLaunchable`] for a non-app
    /// package, [`RuntimeErrorCode::InvalidArgument`] for a non-App-Managed
    /// trust mode or rejected UI slot policy, [`RuntimeErrorCode::LuaFailed`]
    /// when the replacement package fails to load, and the kernel reload or
    /// cancellation errors of the underlying transaction.
    pub async fn reload_app(
        &self,
        instance: &AppInstanceId,
        package: LuaPackage,
    ) -> Result<ReloadOutcome, RuntimeError> {
        self.reload_package_in_instance(instance, package, ReloadPosition::App)
            .await
    }

    /// Hot reloads one mounted app-private plugin of a running app instance.
    ///
    /// This host-only entry point replaces one private plugin activation with a
    /// fresh generation built from `package`. The package must match the
    /// identity of a private plugin currently mounted in `instance`, keep kind
    /// `plugin` when it carries a manifest and keep the default
    /// [`RealmTrustMode::AppManaged`] trust mode. The app package and other
    /// private plugins stay mounted and unaffected; a replacement that would
    /// stop providing a service still required by the app or another plugin,
    /// add a duplicate provider, drop a required provider or create a required
    /// dependency cycle is rejected with
    /// [`RuntimeErrorCode::ReloadRejected`] before any state changes.
    ///
    /// The new generation is prepared while the old one serves. Publication
    /// switches the plugin's services, events, tools, prompt sections, hooks,
    /// UI claims, action tokens and job/interaction/capability authority
    /// atomically; the old generation's jobs, interactions, local UI assets,
    /// pending renders and capabilities are revoked or discarded and its
    /// in-flight service leases drain. Active app runs stay alive and new
    /// service calls resolve against the committed generation. Failed loads
    /// keep the old generation active and serving. Concurrent reloads fail
    /// closed with [`RuntimeErrorCode::ReloadPending`].
    ///
    /// # Errors
    ///
    /// Returns the lifecycle errors of [`RuntimeHandle::reload_app`], and
    /// [`RuntimeErrorCode::ReloadRejected`] when `package` is the app package,
    /// is not a mounted private plugin or breaks the dependency contract, and
    /// [`RuntimeErrorCode::PackageNotLaunchable`] for a non-plugin manifest
    /// kind.
    pub async fn reload_plugin(
        &self,
        instance: &AppInstanceId,
        package: LuaPackage,
    ) -> Result<ReloadOutcome, RuntimeError> {
        self.reload_package_in_instance(instance, package, ReloadPosition::Plugin)
            .await
    }

    /// Hot reloads a package from a validated [`DiscoveredPackage`].
    ///
    /// The discovery descriptor was produced without executing package code
    /// and carries the validated manifest, canonical package root, confined
    /// entry and manifest-bound [`LuaPackage`]. Its manifest kind selects
    /// [`RuntimeHandle::reload_app`] for `app` packages and
    /// [`RuntimeHandle::reload_plugin`] for `plugin` packages; a `skill`
    /// package is rejected with [`RuntimeErrorCode::PackageNotLaunchable`].
    /// Hosts re-run [`discover_packages`](crate::discover_packages) or call
    /// [`RuntimeHandle::reload_package_from_root`] after changing files on
    /// disk so the replacement is revalidated before any generation change.
    ///
    /// # Errors
    ///
    /// Returns the positional reload errors of [`RuntimeHandle::reload_app`]
    /// and [`RuntimeHandle::reload_plugin`].
    pub async fn reload_discovered_package(
        &self,
        instance: &AppInstanceId,
        package: DiscoveredPackage,
    ) -> Result<ReloadOutcome, RuntimeError> {
        let position = match package.kind() {
            PackageKind::App => ReloadPosition::App,
            PackageKind::Plugin => ReloadPosition::Plugin,
            PackageKind::Skill => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::PackageNotLaunchable,
                    format!(
                        "package `{}` has kind `skill` and cannot be reloaded as an app or app-private plugin",
                        package.id()
                    ),
                ))
            }
        };
        self.reload_package_in_instance(instance, package.lua_package().clone(), position)
            .await
    }

    /// Revalidates an on-disk package directory and hot reloads it.
    ///
    /// The directory is validated with the same fail-closed rules as package
    /// discovery before the runtime is touched: a real non-symlink package
    /// root, a strict `manifest/v1` `app.toml` at its root, a confined `.lua`
    /// entry under the canonical root, no symlink, stray or unsupported entry
    /// anywhere in the tree and syntactically valid Lua 5.4 sources. The
    /// package kind in the manifest selects [`RuntimeHandle::reload_app`] or
    /// [`RuntimeHandle::reload_plugin`]; package code executes only after every
    /// validation and compatibility check passed. Changed manifests, entries and
    /// package-local modules are re-read by the fresh App Managed realm, whose
    /// module cache starts empty.
    ///
    /// # Errors
    ///
    /// Returns the discovery manifest, path-escape, layout and root errors of
    /// [`discover_packages`](crate::discover_packages) before any runtime state
    /// changes, and the positional reload errors of
    /// [`RuntimeHandle::reload_app`] and [`RuntimeHandle::reload_plugin`].
    pub async fn reload_package_from_root(
        &self,
        instance: &AppInstanceId,
        package_root: &Path,
    ) -> Result<ReloadOutcome, RuntimeError> {
        let package = crate::package::validate_package_directory(package_root)?;
        self.reload_discovered_package(instance, package).await
    }

    async fn reload_package_in_instance(
        &self,
        instance_id: &AppInstanceId,
        package: LuaPackage,
        position: ReloadPosition,
    ) -> Result<ReloadOutcome, RuntimeError> {
        let instance = self.instance(instance_id)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        let _reload_guard = instance
            .reload_lock
            .try_lock()
            .map_err(|_| reload_pending_error(&instance, package.id()))?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        package.validate().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        validate_reload_role(&package, position)?;
        let target_id = match position {
            ReloadPosition::App => {
                let app_id = instance.app_plugin_id();
                let package_id = PluginId::from_name(package.id().clone());
                if package_id != app_id {
                    return Err(reload_rejected(format!(
                        "the package `{package_id}` does not match app package `{app_id}` of app instance {}",
                        instance.id
                    )));
                }
                app_id
            }
            ReloadPosition::Plugin => {
                let plugin_id = PluginId::from_name(package.id().clone());
                if plugin_id == instance.app_plugin_id() {
                    return Err(reload_rejected(format!(
                        "the package `{plugin_id}` is the app package of app instance {}; reload it with reload_app",
                        instance.id
                    )));
                }
                if instance.package_factory(&plugin_id).is_none() {
                    return Err(reload_rejected(format!(
                        "the package `{plugin_id}` is not mounted as a private plugin of app instance {}",
                        instance.id
                    )));
                }
                plugin_id
            }
        };
        let state = Arc::clone(&self.inner.state);
        let old_factory = match position {
            ReloadPosition::App => instance.app_factory(),
            ReloadPosition::Plugin => instance.package_factory(&target_id).ok_or_else(|| {
                reload_rejected(format!(
                    "the package `{target_id}` is not mounted in app instance {}",
                    instance.id
                ))
            })?,
        };
        let old_package = old_factory.package().clone();
        let old_version = old_package.version().clone();
        let old_handle = state
            .kernel
            .plugin_handle_in(instance.scope.id(), &target_id)
            .ok_or_else(|| {
                reload_rejected(format!(
                    "the package `{target_id}` has no live activation in app instance {}",
                    instance.id
                ))
            })?;
        if old_handle.state() != PluginState::Active {
            return Err(reload_rejected(format!(
                "the package `{target_id}` is not active in app instance {}",
                instance.id
            )));
        }
        let old_generation = old_handle.generation();
        if old_factory
            .active_runtime_for_generation(old_generation)
            .is_none()
        {
            return Err(reload_rejected(format!(
                "the package `{target_id}` has no active Lua runtime generation in app instance {}",
                instance.id
            )));
        }
        validate_reload_dependencies(&instance, position, &target_id, &old_package, &package)?;
        let new_factory = Arc::new(old_factory.reload_factory(package.clone()));
        let new_version = package.version().clone();
        let target_name = KernelName::from_string(target_id.as_str().to_owned());
        let cancel_state = Arc::clone(&state);
        let cancel_instance = Arc::clone(&instance);
        let cancel_target = target_name.clone();
        let kernel_outcome = match state
            .kernel
            .reload_in_with_commit_hook(
                instance.scope.id(),
                Arc::clone(&new_factory) as Arc<dyn PluginFactory>,
                move |handle, _previous_generation| {
                    let new_generation = handle.generation();
                    let _cancelled = cancel_state.cancel_runs_where(|record| {
                        record.instance == *cancel_instance.id.as_name()
                            && record.plugin == cancel_target
                            && record.generation != new_generation
                    });
                },
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => return Err(reload_error(&instance, error)),
        };
        let new_generation = kernel_outcome.handle().generation();
        let previous_generation = kernel_outcome.previous_generation();
        let drain_clean = kernel_outcome.previous_drain().is_clean();
        instance.replace_package(
            &target_id,
            Arc::clone(&new_factory),
            position == ReloadPosition::App,
        );
        let target_name = KernelName::from_string(target_id.as_str().to_owned());
        let _cancelled_late = state.cancel_runs_where(|record| {
            record.instance == *instance.id.as_name()
                && record.plugin == target_name
                && record.generation != new_generation
        });
        let _refresh = instance.registry.refresh().await;
        let epoch = instance.ui.commit_claims();
        instance.ui.request_drain();
        instance.ui.wait_settled(epoch).await?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        let _fact = append_package_reload(
            &state.event_log,
            &instance.id,
            PackageReloadFact {
                plugin: target_id.as_str(),
                role: position.role_label(),
                previous_version: old_version.as_str(),
                version: new_version.as_str(),
                previous_generation,
                generation: new_generation,
            },
        );
        Ok(ReloadOutcome {
            instance: instance.id.clone(),
            plugin_id: target_id,
            app: position == ReloadPosition::App,
            previous_version: old_version,
            version: new_version,
            previous_generation,
            generation: new_generation,
            drain_clean,
        })
    }

    /// Registers one host-resolved local UI asset for a live plugin activation.
    ///
    /// The host supplies pre-decoded, bounded RGBA8 pixel data through
    /// [`UiAssetPixels`]; Lua packages never supply pixels, file paths or URLs.
    /// The runtime binds the registration to the live app instance, kernel
    /// scope, plugin and exact activation generation resolved from `instance`
    /// and `plugin`, under the caller-chosen lookup `name` bounded by
    /// [`crate::ui::MAX_UI_ASSET_NAME_BYTES`]. Registering a duplicate name for
    /// the same activation, exceeding the per-instance live asset capacity or
    /// supplying invalid pixels fails closed with
    /// [`RuntimeErrorCode::UiAssetInvalid`].
    ///
    /// Registration alone does not let Lua see the asset. `freya.ui.asset(name)`
    /// resolves a name only for the exact live activation, only while that
    /// activation holds a host-approved
    /// [`CapabilityRequest::LocalAsset`](crate::CapabilityRequest::LocalAsset)
    /// grant in the runtime Host Capability Broker, and only after the host
    /// separately declared and approved that grant. Unload, reload, stop,
    /// abort, explicit unregistration and host capability revocation all
    /// revoke the registration and any handle already issued for it.
    ///
    /// Registration is atomic with activation lifecycle validation: the
    /// coordinator holds its asset lifecycle lock while it revalidates that the
    /// exact plugin activation generation is still live and then inserts the
    /// asset. A concurrent reload, unload, stop or capability revocation
    /// therefore either fails this registration without inserting anything or
    /// waits and revokes the inserted generation asset, so a stale generation
    /// can never leave an unrevocable asset or leak the per-instance live
    /// capacity.
    ///
    /// # Errors
    ///
    /// Returns the lifecycle and activation errors of
    /// [`RuntimeHandle::capability_subject`],
    /// [`RuntimeErrorCode::CapabilityDenied`] when the activation generation
    /// changes while registering, and [`RuntimeErrorCode::UiAssetInvalid`] for
    /// a rejected registration.
    pub fn register_local_ui_asset(
        &self,
        instance: &AppInstanceId,
        plugin: impl Into<KernelName>,
        name: &str,
        pixels: UiAssetPixels,
    ) -> Result<UiAssetId, RuntimeError> {
        let (instance, subject) = self.inner.state.resolve_plugin_subject(instance, plugin)?;
        let state = Arc::clone(&self.inner.state);
        let instance_id = instance.id.clone();
        let expected_scope = subject.scope_id();
        let expected_plugin = subject.plugin_id().clone();
        let expected_generation = subject.generation();
        instance.ui.register_asset(name, pixels, move || {
            let (_live_instance, live) =
                state.resolve_plugin_subject(&instance_id, expected_plugin.as_str())?;
            if live.scope_id() != expected_scope
                || live.plugin_id() != &expected_plugin
                || live.generation() != expected_generation
            {
                return Err(capability_denied(format!(
                    "plugin {expected_plugin} activation generation {expected_generation} changed while registering a local UI asset"
                )));
            }
            Ok((live.scope_id(), live.plugin_id().clone(), live.generation()))
        })
    }

    /// Removes one named local UI asset from a live plugin activation.
    ///
    /// Previously issued handles for the removed asset are revoked, and a
    /// later render using one fails closed while the last committed snapshot
    /// keeps its owned pixels. Removing a name the live activation did not
    /// register fails closed with [`RuntimeErrorCode::UiAssetInvalid`].
    ///
    /// # Errors
    ///
    /// Returns the lifecycle and activation errors of
    /// [`RuntimeHandle::capability_subject`] and
    /// [`RuntimeErrorCode::UiAssetInvalid`] when no matching asset exists.
    pub fn unregister_local_ui_asset(
        &self,
        instance: &AppInstanceId,
        plugin: impl Into<KernelName>,
        name: &str,
    ) -> Result<(), RuntimeError> {
        let (instance, subject) = self.inner.state.resolve_plugin_subject(instance, plugin)?;
        instance.ui.assets().unregister(
            &instance.id,
            subject.plugin_id(),
            subject.generation(),
            name,
        )
    }

    /// Returns the current owned UI snapshot of one live app instance.
    ///
    /// The snapshot is copied out of the instance's [`UiStateStore`](crate::ui::UiStateStore) and holds
    /// neither the store lock nor any kernel, Lua or frontend handle; a later
    /// commit leaves an already returned snapshot unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] when the instance is not
    /// registered and [`RuntimeErrorCode::InstanceStopped`] when it still has a
    /// record but has stopped.
    pub fn ui_snapshot(&self, instance: &AppInstanceId) -> Result<UiSnapshot, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() {
            return Err(instance_stopped(&instance));
        }
        Ok(instance.ui.snapshot())
    }

    /// Returns the recorded render-failure diagnostics of one live app instance.
    ///
    /// A failed view render keeps the last committed tree and does not advance
    /// the snapshot revision, and a successful `dispatch_ui_action` still
    /// returns `Ok(())` because its Lua effect committed. Frontends use this
    /// method after an action to distinguish a committed re-render from a
    /// failed render and release pending interaction guards instead of
    /// stranding controls. Diagnostics stay recorded until a render succeeds,
    /// the contribution is replaced or removed, or the instance stops.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] when the instance is not
    /// registered and [`RuntimeErrorCode::InstanceStopped`] when it still has a
    /// record but has stopped.
    pub fn ui_render_failures(
        &self,
        instance: &AppInstanceId,
    ) -> Result<Vec<crate::ui::UiRenderFailure>, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() {
            return Err(instance_stopped(&instance));
        }
        Ok(instance.ui.scheduler().render_failures())
    }

    /// Waits for a committed snapshot whose revision differs from
    /// `seen_revision` and returns that owned snapshot.
    ///
    /// The committed revision only ever increases, so a caller passes the
    /// revision of the snapshot it already holds and wakes on the next commit;
    /// the check is `current != seen_revision`, not an ordered comparison, so a
    /// revision that is already different returns immediately on the first
    /// poll. No polling or busy loop is used: the future subscribes to the
    /// instance's revision channel and parks until a publication, removal,
    /// clear or stop wakes every waiter. Dropping the future cancels only its
    /// local subscription; it never mutates the store, wakes another waiter or
    /// leaves a leaked waker.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] when the instance is not
    /// registered before the wait starts, and [`RuntimeErrorCode::InstanceStopped`]
    /// when the instance stops while the wait is parked or already stopped.
    pub async fn wait_ui_snapshot(
        &self,
        instance: &AppInstanceId,
        seen_revision: u64,
    ) -> Result<UiSnapshot, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() {
            return Err(instance_stopped(&instance));
        }
        let mut receiver = instance.ui.subscribe_revision();
        loop {
            if instance.is_stopped() {
                return Err(instance_stopped(&instance));
            }
            let snapshot = instance.ui.snapshot();
            if snapshot.revision() != seen_revision {
                if instance.is_stopped() {
                    return Err(instance_stopped(&instance));
                }
                return Ok(snapshot);
            }
            if receiver.changed().await.is_err() {
                if instance.is_stopped() {
                    return Err(instance_stopped(&instance));
                }
                let snapshot = instance.ui.snapshot();
                if snapshot.revision() != seen_revision {
                    return Ok(snapshot);
                }
                return Err(instance_stopped(&instance));
            }
        }
    }

    /// Dispatches one frontend UI action after authorizing its opaque token.
    ///
    /// The token is resolved to the live app instance whose binding table
    /// issued it and validated against the binding instance, kernel scope,
    /// current committed snapshot revision, active kernel plugin generation,
    /// the package runtime's exact active generation and the registered view
    /// action callback. Only after every check succeeds is the Lua action
    /// invoked on its realm owner thread with a [`CallContext`] carrying the
    /// app, instance, plugin and exact activation generation identity; the
    /// request payload becomes the callback arguments.
    ///
    /// Forged, unknown, revoked, cross-instance, wrong-scope, stale-revision,
    /// stopped-instance, inactive-plugin, missing-action and invalid-payload
    /// tokens are rejected with [`RuntimeErrorCode::UiActionRejected`] before
    /// any Lua callback runs. The action payload is validated iteratively
    /// against the runtime [`ValueLimits`] depth, item, string, whole-value
    /// and finiteness bounds before the realm is touched, so an oversized,
    /// over-deep or non-finite payload can never reach Lua. A failure raised
    /// while invoking an authorized callback maps to
    /// [`RuntimeErrorCode::UiActionFailed`]. After a successful action the
    /// target view is marked dirty, rendered on its realm owner thread and
    /// published as a new snapshot revision before this call returns; every
    /// previously issued action token becomes stale. If that re-render fails
    /// or returns an invalid tree, the last committed tree stays visible, the
    /// failure diagnostic is recorded, the revision does not advance and the
    /// action still returns `Ok(())` because its Lua effect committed.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::UiActionRejected`] for authorization or
    /// payload validation failures, [`RuntimeErrorCode::UiActionFailed`] when
    /// the authorized Lua action callback fails, and
    /// [`RuntimeErrorCode::InstanceStopped`] when the instance stops while the
    /// authorized callback or its re-render is running.
    pub async fn dispatch_ui_action(&self, request: UiActionRequest) -> Result<(), RuntimeError> {
        let token = request.token();
        let instance = self
            .inner
            .state
            .ui_action_instance(token)
            .ok_or_else(|| ui_action_rejected("the UI action token is unknown or revoked"))?;
        if instance.is_stopped() {
            return Err(ui_action_rejected(format!(
                "app instance {} has stopped",
                instance.id
            )));
        }
        let binding = instance.authorize_ui_action(token)?;
        if instance.is_stopped() {
            return Err(ui_action_rejected(format!(
                "app instance {} has stopped",
                instance.id
            )));
        }
        if binding.scope_id() != instance.scope.id() || instance.scope.is_closed() {
            return Err(ui_action_rejected(format!(
                "the UI action token scope does not match app instance {}",
                instance.id
            )));
        }
        let plugin_active = self
            .inner
            .state
            .kernel
            .plugin_handle_in(instance.scope.id(), binding.plugin_id())
            .is_some_and(|handle| {
                handle.state() == PluginState::Active && handle.generation() == binding.generation()
            });
        if !plugin_active {
            return Err(ui_action_rejected(format!(
                "the plugin {} generation is not active",
                binding.plugin_id()
            )));
        }
        let factory = instance
            .package_factory(binding.plugin_id())
            .ok_or_else(|| {
                ui_action_rejected(format!(
                    "the plugin {} is not mounted in app instance {}",
                    binding.plugin_id(),
                    instance.id
                ))
            })?;
        let runtime = factory
            .active_runtime_for_generation(binding.generation())
            .filter(|runtime| runtime.plugin_id() == binding.plugin_id())
            .ok_or_else(|| {
                ui_action_rejected(format!(
                    "the plugin {} generation is not active",
                    binding.plugin_id()
                ))
            })?;
        let view_id = binding.contribution_id().as_str();
        let action = binding.action();
        if runtime.view_registration(view_id).is_none()
            || !runtime
                .action_names(view_id)
                .iter()
                .any(|name| name == action)
        {
            return Err(ui_action_rejected(format!(
                "the UI action `{action}` for view `{view_id}` is not registered by plugin {}",
                binding.plugin_id()
            )));
        }
        let context = instance
            .base_context
            .clone()
            .with_plugin(binding.plugin_id().as_str())
            .with_activation_generation(activation_generation_token(binding.generation()))
            .with_cancellation(Cancellation::new());
        let values = request.into_values();
        if let Err(error) = values.validate(&self.inner.state.value_limits) {
            return Err(ui_action_rejected(format!(
                "the UI action payload is invalid: [{}] {}",
                error.code(),
                error.message()
            )));
        }
        let action_guard = instance.ui.begin_ui_action();
        let outcome = runtime
            .invoke_ui_action(view_id, action, values, &context)
            .await;
        action_guard.finish();
        match outcome {
            Ok(_value) => {
                if instance.is_stopped() {
                    instance.ui.request_drain();
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InstanceStopped,
                        format!(
                            "app instance {} stopped while its UI action was running",
                            instance.id
                        ),
                    ));
                }
                let still_active = self
                    .inner
                    .state
                    .kernel
                    .plugin_handle_in(instance.scope.id(), binding.plugin_id())
                    .is_some_and(|handle| {
                        handle.state() == PluginState::Active
                            && handle.generation() == binding.generation()
                    })
                    && instance
                        .package_factory(binding.plugin_id())
                        .and_then(|factory| {
                            factory.active_runtime_for_generation(binding.generation())
                        })
                        .is_some_and(|runtime| runtime.plugin_id() == binding.plugin_id());
                if !still_active {
                    instance.ui.request_drain();
                    return Err(ui_action_rejected(format!(
                        "the plugin {} generation is no longer active",
                        binding.plugin_id()
                    )));
                }
                let rendered = instance.ui.mark_dirty_and_notify(binding.contribution_id());
                if rendered.is_none() {
                    instance.ui.request_drain();
                }
                if let Some(epoch) = rendered {
                    instance.ui.wait_settled(epoch).await?;
                }
                if instance.is_stopped() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InstanceStopped,
                        format!(
                            "app instance {} stopped while its UI view was rendering",
                            instance.id
                        ),
                    ));
                }
                Ok(())
            }
            Err(error) => {
                instance.ui.request_drain();
                if instance.is_stopped() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InstanceStopped,
                        format!(
                            "app instance {} stopped while its UI action was running",
                            instance.id
                        ),
                    ));
                }
                Err(RuntimeError::new(
                    RuntimeErrorCode::UiActionFailed,
                    format!("the UI action `{action}` failed: {error}"),
                ))
            }
        }
    }

    /// Starts one Lua app command as a cancellable run.
    ///
    /// Starting a run establishes its bounded transient event stream with
    /// `RunEventKind::State(RunState::Running)` at
    /// [`RunEventSequence::FIRST`]. The runtime appends lifecycle state events
    /// automatically and closes the stream with the terminal state after
    /// completion, failure, cancellation or handle drop. Other runtime seams
    /// publish generic payload events with [`RuntimeHandle::emit_run_event`]
    /// and read them through [`RuntimeHandle::subscribe_run_events`].
    pub fn start_run(
        &self,
        instance: &AppInstanceId,
        command: impl Into<String>,
        input: HostValue,
    ) -> Result<RunHandle, RuntimeError> {
        self.start_run_with_observation(instance, command, input, |_| {})
    }

    /// Starts one run and invokes `observe` after initial validation but before
    /// the runs lock inserts the record.
    ///
    /// Production calls use a no-op observer. Unit tests use the seam to make
    /// the stop-versus-start interleaving deterministic without polling.
    fn start_run_with_observation<F>(
        &self,
        instance: &AppInstanceId,
        command: impl Into<String>,
        input: HostValue,
        observe: F,
    ) -> Result<RunHandle, RuntimeError>
    where
        F: FnOnce(&RunId),
    {
        let instance = self.instance(instance)?;
        if instance.is_stopped() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", instance.id),
            ));
        }
        let app_factory = instance.app_factory();
        let app_runtime = app_factory.package_runtime().ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has no active Lua runtime", instance.id),
            )
        })?;
        let app_plugin = PluginId::from_name(app_factory.package().id().clone());
        let activation = self
            .inner
            .state
            .kernel
            .plugin_handle_in(instance.scope.id(), &app_plugin)
            .filter(|handle| {
                handle.state() == PluginState::Active
                    && handle.generation() == app_runtime.generation()
            });
        if activation.is_none() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!(
                    "app instance {} has no active app package activation",
                    instance.id
                ),
            ));
        }
        let run_generation = app_runtime.generation();
        let run_id = self.inner.state.allocate_run();
        observe(&run_id);
        let cancellation = Cancellation::new();
        let events = Arc::new(RunEventStream::new(
            run_id.clone(),
            instance.id.clone(),
            Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY,
        ));
        {
            let mut runs = lock(&self.inner.state.runs);
            // Revalidate the live instance and generation under the runs lock:
            // a concurrent stop scan either observes the inserted record and
            // cancels it or this fence sees the stopped instance first, and a
            // successful reload commit rejects a stale old generation here.
            self.inner.state.run_start_generation_live(
                &instance,
                &app_plugin,
                run_generation,
                &app_runtime,
            )?;
            // Record the `Running` transition before the run becomes reachable
            // under the runs lock. A failed durable append rolls the run start
            // back cleanly: no active record and no handle exist, and the
            // caller receives the structured event log error.
            let _running = append_run_status(
                &self.inner.state.event_log,
                &instance.id,
                &run_id,
                RunState::Running,
            )?;
            let _previous = runs.active.insert(
                run_id.as_name().clone(),
                RunRecord {
                    run: run_id.clone(),
                    instance: instance.id.as_name().clone(),
                    plugin: KernelName::from_string(app_plugin.as_str().to_owned()),
                    generation: run_generation,
                    cancellation: cancellation.clone(),
                    state: RunState::Running,
                    inputs: RunInputQueue::new(self.inner.state.run_input_capacity),
                    events,
                },
            );
        }
        let context = instance
            .base_context
            .clone()
            .with_run(run_id.as_str())
            .with_plugin(app_plugin.as_str())
            .with_activation_generation(activation_generation_token(app_runtime.generation()))
            .with_cancellation(cancellation.clone());
        let command = command.into();
        let realm_future = app_runtime.invoke_command(&command, input, &context);
        let state = Arc::clone(&self.inner.state);
        let running = Arc::clone(&instance);
        let run_name = run_id.as_name().clone();
        let output_run = run_id.clone();
        let output_instance = instance.id.clone();
        let run_cancellation = cancellation.clone();
        let future: RunFuture = Box::pin(async move {
            let value = match realm_future.await {
                Ok(_value) if run_cancellation.is_cancelled() => {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::RunCancelled,
                        "the run was cancelled before its result was published",
                    ));
                }
                Ok(value) => value,
                Err(_error) if run_cancellation.is_cancelled() => {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::RunCancelled,
                        "the run was cancelled while its Lua command was running",
                    ));
                }
                Err(error) => return Err(error.into()),
            };
            if running.is_stopped() {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InstanceStopped,
                    "the app instance stopped before the run result was published",
                ));
            }
            let mut payload = BTreeMap::new();
            let _previous = payload.insert(
                "run".to_owned(),
                HostValue::String(run_name.as_str().to_owned()),
            );
            let _previous = payload.insert(
                "instance".to_owned(),
                HostValue::String(running.id.as_str().to_owned()),
            );
            let _previous = payload.insert("value".to_owned(), value.clone());
            let event = state
                .kernel
                .emit(
                    EventKey::<HostValue>::notify_named("freya.run.completed"),
                    running.scope.id(),
                    Arc::new(HostValue::Map(payload)),
                )
                .await
                .map_err(|error| {
                    RuntimeError::new(RuntimeErrorCode::EventFailed, error.to_string())
                })?;
            if run_cancellation.is_cancelled() {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::RunCancelled,
                    "the run was cancelled while its completion was being published",
                ));
            }
            let _invoked = event.invoked();
            Ok(RunOutcome {
                run: output_run,
                instance: output_instance,
                value,
            })
        });
        Ok(RunHandle {
            id: run_id.clone(),
            future: Some(future),
            guard: Some(RunGuard {
                state: Arc::clone(&self.inner.state),
                run: run_id.as_name().clone(),
                cancellation,
                armed: true,
            }),
        })
    }

    /// Starts and awaits one Lua app command.
    pub async fn run(
        &self,
        instance: &AppInstanceId,
        command: impl Into<String>,
        input: HostValue,
    ) -> Result<RunOutcome, RuntimeError> {
        self.start_run(instance, command, input)?.wait().await
    }

    /// Cancels one active run. Returns whether it was still active.
    ///
    /// Cancelling a `Running` run appends a `RunEventKind::State(RunState::Cancelling)`
    /// event to its transient stream, clears queued steer input and revokes
    /// every pending interaction request bound to the run, waking its waiter
    /// with [`RuntimeErrorCode::InteractionCancelled`]. A later terminal
    /// `Cancelled` event is emitted when the run finishes or its handle is
    /// dropped. Cancelling an already cancelling run is idempotent and emits
    /// no duplicate state event.
    pub fn cancel_run(&self, run: &RunId) -> bool {
        self.inner.state.cancel_active_run(run.as_name())
    }

    /// Returns whether a run is still active.
    pub fn is_run_active(&self, run: &RunId) -> bool {
        lock(&self.inner.state.runs)
            .active
            .contains_key(run.as_name())
    }

    /// Publishes one generic transient run event on an active running run.
    ///
    /// The runtime assigns the next per-run [`RunEventSequence`] in publication
    /// order starting after the automatic `State(Running)` event at
    /// [`RunEventSequence::FIRST`]. Publication happens under the run table lock
    /// so concurrent emitters receive unique contiguous sequences and
    /// subscribers observe one total order; an event can never follow the
    /// terminal close. The event is transient live stream data and is never a
    /// durable EventLog entry.
    ///
    /// `RunEventKind::State` is reserved for runtime lifecycle transitions and
    /// is rejected with [`RuntimeErrorCode::InvalidArgument`]; generic payload
    /// kinds (`StreamChunk` and `ToolProgress`) are validated against the
    /// runtime [`ValueLimits`] and the label bounds from `run/v1`. Validation
    /// happens before sequence assignment, so a rejected event consumes no
    /// sequence.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::RunNotFound`] when the run is unknown to
    /// this runtime, belongs to another runtime, or is already terminal (its
    /// active record is gone; the message distinguishes a retained closed
    /// stream). Returns [`RuntimeErrorCode::EventFailed`] when the run is
    /// cancelling, its owning app instance is not live, or its stream is
    /// closed or its sequence space is exhausted. Returns
    /// [`RuntimeErrorCode::InvalidArgument`] for a runtime-owned state kind or
    /// a label or payload outside the runtime limits.
    pub fn emit_run_event(
        &self,
        run: &RunId,
        kind: RunEventKind,
    ) -> Result<RunEvent, RuntimeError> {
        self.inner.state.emit_run_event(run, kind)
    }

    /// Subscribes to one run's bounded transient event stream.
    ///
    /// `since` is the first [`RunEventSequence`] the subscriber wants,
    /// inclusive. Passing [`RunEventSequence::FIRST`] replays the retained
    /// stream from the automatic `State(Running)` event; passing a previously
    /// delivered event's next sequence resumes strictly after it without
    /// duplicating or missing sequences while the cursor remains inside the
    /// bounded history. Multiple subscribers read independently, and an active
    /// run delivers already-recorded events followed by live events in
    /// sequence order.
    ///
    /// A run that reached a terminal state keeps its closed stream (bounded by
    /// [`Runtime::DEFAULT_RETAINED_RUN_EVENT_STREAMS`]) so a late subscriber can
    /// still replay retained events, observe the terminal state event and then
    /// receive [`RunEventStreamOutcome::Closed`](crate::RunEventStreamOutcome::Closed).
    /// Once a closed stream is evicted or when the run belongs to another
    /// runtime, subscription rejects with [`RuntimeErrorCode::RunNotFound`].
    ///
    /// Each stream retains at most
    /// [`Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY`] events in a bounded ring
    /// and each subscriber owns only a cursor and wake receiver. A subscriber
    /// that falls behind receives
    /// [`RunEventStreamOutcome::Lagged`](crate::RunEventStreamOutcome::Lagged)
    /// and resumes at the oldest retained event; healthy subscribers keep exact
    /// order. Waiting parks on a wake signal without polling, and dropping a
    /// subscription or a pending `next_event` future is cancellation-safe and
    /// leaks no per-subscriber state. Run events are transient and never
    /// require or populate the durable EventLog.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::RunNotFound`] when the run is unknown to
    /// this runtime, belongs to another runtime, or its closed stream was
    /// evicted from bounded retention.
    pub fn subscribe_run_events(
        &self,
        run: &RunId,
        since: RunEventSequence,
    ) -> Result<RunEventSubscription, RuntimeError> {
        self.inner.state.subscribe_run_events(run, since)
    }

    /// Queues one cooperative steer input for an active run and records it as
    /// a durable `user_input` fact on the run's event stream.
    ///
    /// A request is accepted only for a `Running` run created by this runtime
    /// whose owning app instance is still live and not stopped, while the
    /// run's bounded FIFO input queue has capacity. Accepting assigns the next
    /// per-run [`RunInputSequence`] starting at [`RunInputSequence::FIRST`],
    /// appends one bounded `EventLogKind::UserInput` fact carrying the input
    /// value to the runtime-owned run stream and returns a
    /// [`RunSteerReceipt`]. The input is validated against the runtime value
    /// limits and stored as bounded [`HostValue`] data; the caller thread never
    /// runs Lua, and acceptance does not mean Lua has observed or acted on the
    /// input.
    ///
    /// Queue acceptance and durable persistence are atomic: when the event log
    /// append fails (for example a full quota or unavailable store), the
    /// queued input is rolled back, its per-run input sequence is restored and
    /// `steer_run` returns the structured event log error. A rejected,
    /// overflowing, foreign, cancelling or terminal request records no durable
    /// `user_input` fact.
    ///
    /// The queue capacity defaults to
    /// [`Runtime::DEFAULT_RUN_INPUT_CAPACITY`] and can be configured with
    /// [`Runtime::with_run_input_capacity`]. A full queue fails fast with
    /// [`RuntimeErrorCode::RunInputRejected`] instead of blocking.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::RunInputRejected`] when the run is unknown
    /// or foreign to this runtime, is `Cancelling` or terminal, its owning app
    /// instance is stopped, the input exceeds the runtime value limits, the
    /// per-run input sequence space is exhausted, or the bounded input queue
    /// is full. Returns the structured event log error
    /// ([`RuntimeErrorCode::EventLogFull`],
    /// [`RuntimeErrorCode::EventLogUnavailable`],
    /// [`RuntimeErrorCode::EventLogInvalid`] or
    /// [`RuntimeErrorCode::InvalidArgument`]) when the durable append fails.
    pub fn steer_run(&self, request: RunSteerRequest) -> Result<RunSteerReceipt, RuntimeError> {
        let run_id = request.run_id().clone();
        let input = request.into_input();
        let sequence = self.inner.state.steer_run(&run_id, input)?;
        Ok(RunSteerReceipt::new(run_id, sequence))
    }

    /// Removes and returns the oldest queued steer input for one active run.
    ///
    /// The caller supplies the owning app instance identity as well as the run
    /// identity, so input queued for one instance cannot be dequeued through
    /// another. Only a live `Running` run yields input; an active run with an
    /// empty queue returns `Ok(None)`. This method never calls Lua.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::RunInputRejected`] when the run is unknown
    /// or foreign, belongs to another app instance, is cancelling or terminal,
    /// or its owning app instance is stopped.
    pub fn take_run_input(
        &self,
        instance: &AppInstanceId,
        run: &RunId,
    ) -> Result<Option<RunInput>, RuntimeError> {
        self.inner
            .state
            .take_run_input(instance.as_str(), run.as_str(), None)
    }

    /// Removes and returns the oldest queued steer input for the run and owner
    /// named by a Lua-host [`CallContext`].
    ///
    /// This is the runtime consumption seam for the Lua `freya.run` SDK.
    /// The context's app instance identity and run identity must match the
    /// active run's owner, and its plugin identity must be the run's owner or
    /// an active app-private plugin of the same live instance, so queued input
    /// cannot be consumed by a different run, another app instance or an
    /// unmounted, foreign or stale plugin. It does not call Lua. An active run
    /// with an empty queue returns `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::RunInputRejected`] when the context lacks
    /// an instance, run or plugin identity, is cancelled, or names an unknown,
    /// foreign, mismatched, cancelling, terminal or stopped-instance run.
    pub fn take_run_input_for_context(
        &self,
        context: &CallContext,
    ) -> Result<Option<RunInput>, RuntimeError> {
        self.inner.state.take_run_input_for_context(context)
    }

    /// Registers one generic pending interaction request for a live caller.
    ///
    /// The caller [`CallContext`] supplies the app package, app instance,
    /// plugin, optional run identity and activation generation token. The
    /// runtime resolves the live app instance, verifies that the caller's app
    /// package owns it, that the plugin activation is currently `Active` in the
    /// instance scope and that the package runtime's exact generation is active
    /// and matches the context activation generation token, and that any run
    /// binding names an active `Running` run owned by that instance, either by
    /// the calling plugin or by the app package while the caller is an active
    /// app-private plugin of the same instance. The kernel scope is assigned by
    /// the runtime, never by the caller. The prompt's title and body are bounded by
    /// [`InteractionPrompt`], its payload is validated against the runtime
    /// value limits, and the instance pending table enforces its bounded
    /// capacity (default [`Runtime::DEFAULT_INTERACTION_CAPACITY`], configurable
    /// with [`Runtime::with_interaction_capacity`]).
    ///
    /// The request is registered with a process-wide unique non-zero
    /// [`InteractionToken`] and [`InteractionRequestId`] and exposed to
    /// frontends as a read-only [`PendingInteraction`] view through
    /// [`RuntimeHandle::pending_interactions`]. The returned
    /// [`InteractionHandle`] carries only the correlation identity; the
    /// requester awaits the single [`InteractionResolution`] with
    /// [`InteractionHandle::wait`]. Dropping the handle revokes the pending
    /// request.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InteractionRejected`] when the caller
    /// context is missing an identity or cancelled, names an unknown, foreign
    /// or stopped instance, app or plugin, refers to an inactive generation or
    /// run that is missing, foreign, cancelling or terminal, exceeds the
    /// runtime value limits, targets a revoked activation generation, or the
    /// instance pending table is full. The runtime never calls Lua from this
    /// method.
    pub fn request_interaction(
        &self,
        context: &CallContext,
        prompt: InteractionPrompt,
    ) -> Result<InteractionHandle, RuntimeError> {
        self.inner.state.open_interaction(context, prompt)
    }

    /// Returns owned read-only views of one live instance's pending
    /// interactions.
    ///
    /// Views are ordered by runtime request identity and carry the opaque
    /// [`InteractionToken`] a frontend presents to answer each request. They
    /// expose no runtime table, kernel scope, Lua state, capability object or
    /// other authority handle, and a later resolve or revocation leaves an
    /// already returned view unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] when the instance is not
    /// registered and [`RuntimeErrorCode::InstanceStopped`] when it still has a
    /// record but has stopped.
    pub fn pending_interactions(
        &self,
        instance: &AppInstanceId,
    ) -> Result<Vec<PendingInteraction>, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        Ok(instance.interactions.pending())
    }

    /// Returns the owned, revisioned pending interaction snapshot of one live
    /// instance.
    ///
    /// The snapshot carries the owning instance, the monotonic pending-table
    /// revision and the pending views in request identity order. Every open,
    /// resolution, revocation and instance close advances the revision, so a
    /// frontend that holds a snapshot passes its revision to
    /// [`RuntimeHandle::wait_pending_interaction_snapshot`] to park without
    /// polling.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] when the instance is not
    /// registered and [`RuntimeErrorCode::InstanceStopped`] when it is stopped.
    pub fn pending_interaction_snapshot(
        &self,
        instance: &AppInstanceId,
    ) -> Result<PendingInteractionSnapshot, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        Ok(instance.interactions.snapshot())
    }

    /// Waits for a pending interaction snapshot whose revision differs from
    /// `seen_revision` and returns it.
    ///
    /// The wait subscribes to the instance's pending-table revision channel
    /// and parks until a request opens, resolves, is revoked or the instance
    /// stops. No polling or busy loop is used; dropping the future releases
    /// only its local subscription. The check is `current != seen_revision`,
    /// matching [`RuntimeHandle::wait_ui_snapshot`], so a snapshot that has
    /// already advanced returns immediately.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] when the instance is not
    /// registered before the wait starts, and
    /// [`RuntimeErrorCode::InstanceStopped`] when the instance stops while the
    /// wait is parked or was already stopped.
    pub async fn wait_pending_interaction_snapshot(
        &self,
        instance: &AppInstanceId,
        seen_revision: u64,
    ) -> Result<PendingInteractionSnapshot, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        let mut receiver = instance.interactions.subscribe_revision();
        loop {
            if instance.is_stopped() || instance.scope.is_closed() {
                return Err(instance_stopped(&instance));
            }
            let snapshot = instance.interactions.snapshot();
            if snapshot.revision() != seen_revision {
                if instance.is_stopped() || instance.scope.is_closed() {
                    return Err(instance_stopped(&instance));
                }
                return Ok(snapshot);
            }
            if receiver.changed().await.is_err() {
                if instance.is_stopped() || instance.scope.is_closed() {
                    return Err(instance_stopped(&instance));
                }
                let snapshot = instance.interactions.snapshot();
                if snapshot.revision() != seen_revision {
                    return Ok(snapshot);
                }
                return Err(instance_stopped(&instance));
            }
        }
    }

    /// Answers one pending interaction request once.
    ///
    /// `instance` is the expected owning app instance: a token issued for
    /// another instance, or an unknown, forged, revoked or already-resolved
    /// token, is rejected before any request is consumed. Before recording the
    /// single resolution the runtime revalidates the pending binding: the
    /// instance is live and not stopped, its kernel scope is open, the exact
    /// plugin activation generation that requested the interaction is still
    /// active, and a run-bound request still names an active `Running` run
    /// owned by that instance, either by the requesting plugin or by the app
    /// package while the requester is an active app-private plugin. The
    /// response payload is validated
    /// against the runtime value limits; a rejected payload leaves the request
    /// pending so a corrected response can still answer it. The decision and
    /// payload are recorded once, the pending entry and token are removed and
    /// the requester handle wakes; a second resolve of the same token is
    /// rejected.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InteractionRejected`] when the expected
    /// instance is unknown or stopped, the token is unknown, forged, foreign,
    /// stale, revoked, terminal or already resolved, the pending binding is no
    /// longer live, or the response payload exceeds the runtime value limits.
    /// The runtime never calls Lua from this method.
    pub fn resolve_interaction(
        &self,
        instance: &AppInstanceId,
        response: InteractionResponse,
    ) -> Result<InteractionResolution, RuntimeError> {
        let (token, decision, payload) = response.into_parts();
        let instance = {
            let instances = lock(&self.inner.state.instances);
            instances.get(instance.as_name()).cloned()
        }
        .ok_or_else(|| interaction_rejected(format!("app instance {instance} is not running")))?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(interaction_rejected(format!(
                "app instance {} has stopped",
                instance.id
            )));
        }
        let pending = instance.interactions.pending_for_token(token).ok_or_else(|| {
            interaction_rejected(format!(
                "the interaction token is unknown, foreign, revoked or already resolved for app instance {}",
                instance.id
            ))
        })?;
        self.inner
            .state
            .validate_pending_interaction(&instance, &pending)?;
        instance.interactions.resolve_token(
            token,
            decision,
            payload,
            &self.inner.state.value_limits,
        )
    }

    /// Revokes one pending interaction request by correlation identity.
    ///
    /// Returns `true` when a live pending request was removed and its waiter
    /// resolved with [`RuntimeErrorCode::InteractionCancelled`]. Revocation is
    /// idempotent: an unknown, already-resolved or already-revoked request
    /// returns `false` and no token is ever reissued.
    pub fn revoke_interaction(&self, request_id: &InteractionRequestId) -> bool {
        let instance = {
            let instances = lock(&self.inner.state.instances);
            instances
                .values()
                .find(|instance| instance.interactions.contains_request(request_id))
                .cloned()
        };
        match instance {
            Some(instance) => instance
                .interactions
                .revoke_request(request_id, "the interaction request was revoked"),
            None => false,
        }
    }

    /// Revokes one pending interaction request by its opaque token.
    ///
    /// Returns `true` when the token named a live pending request and its
    /// waiter was resolved with [`RuntimeErrorCode::InteractionCancelled`].
    /// Revocation is idempotent: an unknown, forged, already-resolved or
    /// already-revoked token returns `false`. A revoked token stays rejected
    /// by every later [`RuntimeHandle::resolve_interaction`] call and is never
    /// reissued.
    pub fn revoke_interaction_token(&self, token: InteractionToken) -> bool {
        let instance = {
            let instances = lock(&self.inner.state.instances);
            instances
                .values()
                .find(|instance| instance.interactions.contains_token(token))
                .cloned()
        };
        match instance {
            Some(instance) => instance
                .interactions
                .revoke_token(token, "the interaction request was revoked"),
            None => false,
        }
    }

    /// Submits one bounded background job for a live app instance and active
    /// plugin activation.
    ///
    /// `plugin` names a live plugin activation mounted in `instance`; the
    /// runtime resolves the plugin identity, activation generation and kernel
    /// scope from live state and binds the job to them. The bounded [`JobSpec`]
    /// is validated against the runtime value limits, the accepted `queued`
    /// durable fact is appended fail-closed to the job's `job:<n>` event log
    /// stream and a concurrency slot is scheduled on the host executor without
    /// blocking the caller. `work` runs only when a slot is free and receives
    /// the owned [`JobContext`] and bounded input; it must return a bounded
    /// [`JobWorkFuture`]. A panic in the closure or future settles only that
    /// job as `failed`.
    ///
    /// Dropping the returned [`JobHandle`] only stops observing: the job
    /// continues under the app instance until it reaches a terminal state or is
    /// cancelled explicitly or by lifecycle revocation.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`] when `instance` is not live,
    /// [`RuntimeErrorCode::JobRejected`] when the plugin activation is missing,
    /// inactive or stale or the label/input is invalid or oversized,
    /// [`RuntimeErrorCode::JobFull`] when the active job capacity is exhausted
    /// and the structured event log error when the accepted `queued` fact
    /// cannot be persisted (fail-closed: no job is registered).
    pub fn submit_job<F>(
        &self,
        instance: &AppInstanceId,
        plugin: impl Into<KernelName>,
        spec: JobSpec,
        work: F,
    ) -> Result<JobHandle, RuntimeError>
    where
        F: FnOnce(JobContext, HostValue) -> JobWorkFuture + Send + 'static,
    {
        self.inner
            .state
            .submit_job(instance, plugin, spec, Box::new(work))
    }

    /// Returns one owned job record from a live app instance's job table.
    ///
    /// The record is a point-in-time owned value carrying the protocol
    /// version, job identity, owning instance, plugin, generation, scope,
    /// label, closed state and any terminal result or failure. It holds no
    /// runtime table, executor, Lua state or frontend handle and grants no
    /// authority.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::JobNotFound`] when no live app instance
    /// holds the job in its active or retained terminal table.
    pub fn job(&self, job_id: &JobId) -> Result<JobRecord, RuntimeError> {
        let coordinator = self.inner.state.job_coordinator(job_id)?;
        coordinator.record_host(*job_id)
    }

    /// Lists bounded summaries of every retained job of one live app instance.
    ///
    /// Summaries are ordered by runtime job identity and carry no input,
    /// result, failure or authority handle.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`] when the instance is not live.
    pub fn list_jobs(&self, instance: &AppInstanceId) -> Result<Vec<JobSummary>, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        Ok(instance.jobs.list())
    }

    /// Requests cancellation of one retained job. Returns whether a live
    /// queued or running job was newly cancelled.
    ///
    /// Cancelling a queued job removes it before any work runs; cancelling a
    /// running job transitions it to `cancelling`, signals its cancellation
    /// token and settles `cancelled` promptly when the supervising task drops
    /// the work future. Cancelling an already cancelling or terminal job is
    /// idempotent and returns `false`; a terminal cancelled job stays in the
    /// retained terminal table.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::JobNotFound`] when no live app instance
    /// holds the job in its active or retained terminal table.
    pub fn cancel_job(&self, job_id: &JobId) -> Result<bool, RuntimeError> {
        let coordinator = self.inner.state.job_coordinator(job_id)?;
        coordinator.cancel_host(*job_id)
    }

    /// Waits for one retained job's terminal outcome.
    ///
    /// A succeeded or failed job yields its owned terminal [`JobRecord`]. A
    /// job cancelled by its owner, plugin activation generation or app
    /// instance lifecycle returns a structured
    /// [`RuntimeErrorCode::JobCancelled`] error. The wait parks on the owning
    /// coordinator's watch signal without polling; dropping the future only
    /// stops observing and never cancels the job or leaks runtime state.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::JobNotFound`] for an unknown or evicted job
    /// identity and [`RuntimeErrorCode::JobCancelled`] for a cancelled or
    /// revoked job.
    pub async fn wait_job(&self, job_id: &JobId) -> Result<JobRecord, RuntimeError> {
        let coordinator = self.inner.state.job_coordinator(job_id)?;
        match coordinator.subscribe_host(*job_id)? {
            JobWaitStart::Settled(record) => Ok(record),
            JobWaitStart::Cancelled(error) => Err(error),
            JobWaitStart::Waiting(receiver) => wait_for_outcome(receiver).await,
        }
    }

    /// Calls a Lua service provided in one app instance's scope.
    ///
    /// This host entry point acts as the app package activation of `instance`:
    /// the service callback executes with the provider's activation identity so
    /// its UI view ownership, logging and job/interaction binding stay bound to
    /// the provider generation, while host capability checks and rechecks
    /// evaluate the app package activation's own host-approved grants through a
    /// delegated [`CallPrincipal`]. The provider's broader grants are never
    /// added implicitly, and the provider must declare the invoked service in
    /// its kernel descriptor (the kernel scope resolves only published service
    /// registrations).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`] when the instance is not live, the
    /// kernel service-resolution errors when the service is absent or revoked,
    /// [`RuntimeErrorCode::CapabilityDenied`] when the app package activation
    /// is not live, and the callback's structured Lua failure when it fails.
    pub async fn call_service(
        &self,
        instance: &AppInstanceId,
        service: impl Into<KernelName>,
        arguments: HostValue,
    ) -> Result<HostValue, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", instance.id),
            ));
        }
        let app_plugin_id = instance.app_factory().package().id().clone();
        let (_instance, caller_subject) = self
            .inner
            .state
            .resolve_plugin_subject(&instance.id, app_plugin_id.as_str())?;
        let caller_context = instance
            .base_context
            .clone()
            .with_plugin(app_plugin_id.as_str())
            .with_activation_generation(activation_generation_token(caller_subject.generation()))
            .with_cancellation(Cancellation::new());
        let key = ServiceKey::<dyn LuaService>::from_name(service.into());
        let resolved = instance.scope.resolve_leased(key)?;
        let generation = resolved.lease().generation();
        let provider = instance.plugin_for_generation(generation).ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::LuaFailed,
                format!(
                    "[SERVICE_REJECTED] service generation {generation} has no active provider plugin"
                ),
            )
        })?;
        let context = service_callee_context(
            &instance,
            &provider,
            generation,
            &caller_subject,
            &caller_context,
        );
        Ok(resolved.call(arguments, &context).await?)
    }

    /// Invokes one broker-mediated Lua tool through the guarded dispatcher.
    ///
    /// This host entry point acts as the app package activation of `instance`.
    /// The call is authorized against that activation's runtime-resolved
    /// [`CapabilitySubject`] and requires a host-approved
    /// [`CapabilityRequest::ToolCall`](crate::CapabilityRequest::ToolCall)
    /// grant recorded with [`RuntimeHandle::declare_plugin_capabilities`] and
    /// [`RuntimeHandle::approve_plugin_capabilities`]. Before any Lua callback
    /// runs the guarded dispatcher also verifies that the tool is active and
    /// source-listed in the instance registry and validates the argument object
    /// against the tool's closed `input_schema` subset.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`] for lifecycle failures,
    /// [`RuntimeErrorCode::CapabilityUndeclared`],
    /// [`RuntimeErrorCode::CapabilityDenied`] or
    /// [`RuntimeErrorCode::CapabilityRevoked`] for broker denials,
    /// [`RuntimeErrorCode::InvalidArgument`] for invalid names or arguments,
    /// [`RuntimeErrorCode::ToolFailed`] for unknown/inactive tools or tool
    /// execution failures and [`RuntimeErrorCode::ToolDenied`] when a tool
    /// refuses the call under its own policy. No Lua callback runs on a guard
    /// failure.
    pub async fn invoke_tool(
        &self,
        instance: &AppInstanceId,
        name: &str,
        arguments: HostValue,
    ) -> Result<HostValue, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", instance.id),
            ));
        }
        let app_plugin_id = instance.app_factory().package().id().clone();
        let (_instance, subject) = self
            .inner
            .state
            .resolve_plugin_subject(&instance.id, app_plugin_id.as_str())?;
        let context = instance
            .base_context
            .clone()
            .with_plugin(app_plugin_id.as_str())
            .with_activation_generation(activation_generation_token(subject.generation()))
            .with_cancellation(Cancellation::new());
        self.dispatch_tool_call(instance, &context, name, arguments)
            .await
    }

    /// Invokes one broker-mediated Lua tool in `instance` for a Rust-attached
    /// caller context.
    ///
    /// The target `instance` must be the same app instance named by `context`.
    /// The caller [`CallContext`] names the app package, app instance, plugin
    /// activation and activation generation token whose runtime-resolved subject
    /// is checked for a host-approved `ToolCall` grant. Kernel scope is assigned
    /// by the runtime from the live activation; the activation generation token
    /// must match the live published generation, and a missing, foreign, staged,
    /// stale, stopped or inactive identity fails closed with
    /// [`RuntimeErrorCode::CapabilityDenied`] before any Lua callback runs.
    /// The context cancellation token is observed before dispatch and before a
    /// result is published.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::Cancelled`] when the context is cancelled,
    /// the same capability, argument, tool and lifecycle errors as
    /// [`RuntimeHandle::invoke_tool`], and [`RuntimeErrorCode::CapabilityDenied`]
    /// when `context` names a different or missing caller identity.
    pub async fn invoke_tool_with_context(
        &self,
        instance: &AppInstanceId,
        context: &CallContext,
        name: &str,
        arguments: HostValue,
    ) -> Result<HostValue, RuntimeError> {
        if context.is_cancelled() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::Cancelled,
                "the tool call was cancelled before dispatch",
            ));
        }
        let target = self.instance(instance)?;
        if target.is_stopped() || target.scope.is_closed() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", target.id),
            ));
        }
        match context.instance_id() {
            Some(caller_instance) if caller_instance == target.id.as_str() => {}
            _ => {
                return Err(capability_denied(format!(
                    "the caller context does not identify app instance {}",
                    target.id
                )))
            }
        }
        self.dispatch_tool_call(target, context, name, arguments)
            .await
    }

    async fn dispatch_tool_call(
        &self,
        instance: Arc<AppInstance>,
        context: &CallContext,
        name: &str,
        arguments: HostValue,
    ) -> Result<HostValue, RuntimeError> {
        if context.is_cancelled() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::Cancelled,
                "the tool call was cancelled before dispatch",
            ));
        }
        let (resolved_instance, subject) = self
            .inner
            .state
            .resolve_caller_subject(context)
            .map_err(|error| runtime_guard_error(GuardFailure::Capability(error)))?;
        if resolved_instance.id != instance.id {
            return Err(capability_denied(format!(
                "the caller context resolved app instance {}, not {}",
                resolved_instance.id, instance.id
            )));
        }
        let instance = resolved_instance;
        let prepared = prepare_tool_call(&self.inner.state, &instance, &subject, name, &arguments)
            .map_err(runtime_guard_error)?;
        if context.is_cancelled() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::Cancelled,
                "the tool call was cancelled before dispatch",
            ));
        }
        // Only an authorized, schema-validated, active and non-reentrant call
        // reaches this point; record the durable call fact before execution
        // begins and refuse to execute when it cannot be persisted.
        let call_id = append_tool_call(
            &self.inner.state.event_log,
            &instance.id,
            context.run_id(),
            name,
            arguments,
        )?;
        let outcome = call_registered(&prepared).await;
        let payload = match &outcome {
            Ok(content) => {
                tool_success_payload(content_to_value(content, &self.inner.state.value_limits))
            }
            Err(error) => execution_failure_payload(error),
        };
        append_tool_result(
            &self.inner.state.event_log,
            &instance.id,
            context.run_id(),
            &call_id,
            payload,
        )?;
        match outcome {
            Ok(content) => {
                if context.is_cancelled() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::Cancelled,
                        "the tool call was cancelled before its result was returned",
                    ));
                }
                if instance.is_stopped() || instance.scope.is_closed() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InstanceStopped,
                        format!(
                            "app instance {} stopped while the tool call was running",
                            instance.id
                        ),
                    ));
                }
                Ok(content_to_value(&content, &self.inner.state.value_limits))
            }
            Err(error) => Err(runtime_execution_error(&instance, context, error)),
        }
    }

    /// Returns the runtime-resolved capability subject for one live plugin
    /// activation in an app instance.
    ///
    /// This is a host-only read view for diagnostics and host configuration;
    /// Lua packages cannot reach [`RuntimeHandle`]. The subject contains no
    /// grant or capability object and records only the app, instance, plugin,
    /// activation generation and kernel scope the runtime assigned.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`] when the instance is not live and
    /// [`RuntimeErrorCode::CapabilityDenied`] when the plugin activation is not
    /// mounted and active.
    pub fn capability_subject(
        &self,
        instance: &AppInstanceId,
        plugin: impl Into<KernelName>,
    ) -> Result<CapabilitySubject, RuntimeError> {
        let (_instance, subject) = self.inner.state.resolve_plugin_subject(instance, plugin)?;
        Ok(subject)
    }

    /// Records capability declarations for one live plugin activation.
    ///
    /// Manifest-bound packages bind their parsed manifest capability
    /// declarations automatically during activation; this host-only API adds
    /// or replaces declarations for one live plugin activation, for example for
    /// an inline package without a manifest. `declaration` records requests
    /// only and grants no authority. The host must approve matching grants with
    /// [`RuntimeHandle::approve_plugin_capabilities`] before the activation can
    /// perform the capability. Lua packages cannot call this method.
    ///
    /// # Errors
    ///
    /// Returns the lifecycle and activation errors of
    /// [`RuntimeHandle::capability_subject`] and
    /// [`RuntimeErrorCode::CapabilityRevoked`] when the activation subject was
    /// already revoked.
    pub fn declare_plugin_capabilities(
        &self,
        instance: &AppInstanceId,
        plugin: impl Into<KernelName>,
        declaration: CapabilityDeclaration,
    ) -> Result<CapabilitySubject, RuntimeError> {
        let (_instance, subject) = self.inner.state.resolve_plugin_subject(instance, plugin)?;
        self.inner
            .state
            .capabilities
            .declare(&subject, declaration)?;
        Ok(subject)
    }

    /// Records host approval of declared capabilities for one live plugin
    /// activation.
    ///
    /// Approval is the host-authority step. Every grant must match a request
    /// the same activation declared; approval is atomic and returns the
    /// activation's effective grants. Lua packages cannot reach this method.
    ///
    /// # Errors
    ///
    /// Returns the lifecycle and activation errors of
    /// [`RuntimeHandle::capability_subject`],
    /// [`RuntimeErrorCode::CapabilityUndeclared`] for an undeclared grant and
    /// [`RuntimeErrorCode::CapabilityRevoked`] for a revoked activation.
    pub fn approve_plugin_capabilities(
        &self,
        instance: &AppInstanceId,
        plugin: impl Into<KernelName>,
        grants: impl IntoIterator<Item = CapabilityGrant>,
    ) -> Result<EffectiveGrants, RuntimeError> {
        let (_instance, subject) = self.inner.state.resolve_plugin_subject(instance, plugin)?;
        self.inner.state.capabilities.approve(&subject, grants)
    }

    /// Returns the host-approved effective grants for one live plugin
    /// activation.
    ///
    /// A declaration alone never appears here; an undeclared or revoked
    /// activation returns an empty grant set.
    ///
    /// # Errors
    ///
    /// Returns the lifecycle and activation errors of
    /// [`RuntimeHandle::capability_subject`].
    pub fn effective_plugin_capabilities(
        &self,
        instance: &AppInstanceId,
        plugin: impl Into<KernelName>,
    ) -> Result<EffectiveGrants, RuntimeError> {
        let (_instance, subject) = self.inner.state.resolve_plugin_subject(instance, plugin)?;
        Ok(self.inner.state.capabilities.effective_grants(&subject))
    }

    /// Revokes every capability subject belonging to one plugin in one app
    /// instance.
    ///
    /// Revocation is terminal for the current activation generation: later
    /// tool checks fail with [`RuntimeErrorCode::CapabilityRevoked`] until a
    /// reloaded activation declares and is approved again. Returns the number
    /// of live subjects newly revoked; repeated revocation is idempotent. This
    /// host-only method never calls Lua.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] when the instance is not
    /// registered.
    pub fn revoke_plugin_capabilities(
        &self,
        instance: &AppInstanceId,
        plugin: impl Into<KernelName>,
    ) -> Result<usize, RuntimeError> {
        let instance = self.instance(instance)?;
        let plugin_id = PluginId::from_name(plugin.into());
        let revoked = self
            .inner
            .state
            .capabilities
            .revoke_plugin(&instance.id, &plugin_id);
        instance.ui.revoke_plugin_assets(&plugin_id);
        Ok(revoked)
    }

    /// Revokes every capability subject in one app instance and permanently
    /// tombstones that instance identity.
    ///
    /// This is a host-only explicit revocation entry point; lifecycle stop and
    /// abort paths call the same revocation automatically. Returns the number
    /// of live subjects newly revoked.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] when the instance is not
    /// registered.
    pub fn revoke_instance_capabilities(
        &self,
        instance: &AppInstanceId,
    ) -> Result<usize, RuntimeError> {
        let instance = self.instance(instance)?;
        instance.ui.clear_assets();
        Ok(self.inner.state.capabilities.revoke_instance(&instance.id))
    }

    /// Returns the tool definitions currently listed for one instance.
    pub fn tool_definitions(
        &self,
        instance: &AppInstanceId,
    ) -> Result<Vec<ToolDefinition>, RuntimeError> {
        let instance = self.instance(instance)?;
        Ok(instance.registry.definitions())
    }

    /// Collects the prompt sections contributed by the active packages of one
    /// live app instance.
    ///
    /// Section callbacks run on their owning realm owner threads in
    /// deterministic order: ascending priority, then ascending section id,
    /// then ascending plugin identity. Each callback returns bounded UTF-8
    /// text; contributions are capped at [`MAX_PROMPT_SECTIONS`](crate::MAX_PROMPT_SECTIONS)
    /// sections,
    /// [`MAX_PROMPT_SECTION_BYTES`](crate::MAX_PROMPT_SECTION_BYTES) per section and
    /// [`MAX_PROMPT_TOTAL_BYTES`](crate::MAX_PROMPT_TOTAL_BYTES)
    /// total. Staged, revoked, reloaded and stopped generations never
    /// contribute. The runtime builds no prompt text or policy of its own.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`] for an unknown or stopped
    /// instance, [`RuntimeErrorCode::InvalidArgument`] for an invalid context,
    /// [`RuntimeErrorCode::Cancelled`] when the request was cancelled,
    /// [`RuntimeErrorCode::LuaFailed`] when a callback failed and
    /// [`RuntimeErrorCode::ExtensionRejected`] when a contribution was
    /// malformed or exceeded a protocol bound.
    pub async fn collect_prompt_sections(
        &self,
        instance: &AppInstanceId,
        request: crate::extensions::PromptSectionRequest,
    ) -> Result<crate::extensions::PromptCollection, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        crate::extensions::collect_prompt_sections(
            &instance,
            request,
            &self.inner.state.value_limits,
        )
        .await
    }

    /// Invokes one backend-hook chain of a live app instance.
    ///
    /// Only active registrations whose hook name and closed
    /// [`crate::extensions::BackendHookMode`] match run. Callbacks execute on
    /// their owning realm owner threads in deterministic order: ascending
    /// priority, then ascending plugin identity, then registration order.
    /// Observe failures are collected in the report, while a transform or
    /// intercept failure fails the whole invocation. Payloads and counts are
    /// bounded by the extension protocol limits and the runtime value limits.
    /// The runtime invokes hooks only on request; it builds no agent loop,
    /// prompt assembly or policy.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`] for an unknown or stopped
    /// instance, [`RuntimeErrorCode::InvalidArgument`] for an invalid request
    /// name or payload, [`RuntimeErrorCode::Cancelled`] when the request was
    /// cancelled, [`RuntimeErrorCode::LuaFailed`] when a callback failed and
    /// [`RuntimeErrorCode::ExtensionRejected`] when a contribution was
    /// malformed or exceeded a protocol bound.
    pub async fn invoke_backend_hook(
        &self,
        instance: &AppInstanceId,
        request: crate::extensions::BackendHookRequest,
    ) -> Result<crate::extensions::BackendHookReport, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(instance_stopped(&instance));
        }
        crate::extensions::invoke_backend_hook(&instance, request, &self.inner.state.value_limits)
            .await
    }

    /// Returns the purr-kit source backing one instance's Lua tools.
    pub fn tool_source(&self, instance: &AppInstanceId) -> Option<Arc<LuaToolSource>> {
        lock(&self.inner.state.instances)
            .get(instance.as_name())
            .map(|instance| Arc::clone(&instance.tool_source))
    }

    /// Emits one live kernel event in an app instance scope.
    pub async fn emit(
        &self,
        instance: &AppInstanceId,
        event: impl Into<KernelName>,
        payload: HostValue,
    ) -> Result<usize, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", instance.id),
            ));
        }
        let report = self
            .inner
            .state
            .kernel
            .emit(
                EventKey::<HostValue>::notify_named(event),
                instance.scope.id(),
                Arc::new(payload),
            )
            .await
            .map_err(|error| RuntimeError::new(RuntimeErrorCode::EventFailed, error.to_string()))?;
        Ok(report.invoked())
    }

    /// Returns the app runtime of one instance, for command inspection.
    pub fn app_runtime(&self, instance: &AppInstanceId) -> Option<Arc<LuaPackageRuntime>> {
        lock(&self.inner.state.instances)
            .get(instance.as_name())
            .and_then(|instance| instance.app_factory().package_runtime())
    }

    /// Returns the runtime-owned durable event stream identity for package
    /// reload facts of one app instance (`instance:packages`).
    ///
    /// Each successfully committed [`RuntimeHandle::reload_app`],
    /// [`RuntimeHandle::reload_plugin`],
    /// [`RuntimeHandle::reload_discovered_package`] or
    /// [`RuntimeHandle::reload_package_from_root`] appends one bounded
    /// `eventlog/v1` `workflow_transition` fact to this stream: the source and
    /// target state labels are the replaced and committed package versions and
    /// the payload carries the plugin identity, role and activation
    /// generations. Failed reloads append nothing.
    pub fn package_event_stream() -> Result<EventStreamId, RuntimeError> {
        package_event_stream()
    }

    /// Returns the runtime-owned durable event stream identity for one run.
    ///
    /// The runtime records a run's durable semantic facts on this stream:
    /// its `run_status_change` transitions, accepted steer `user_input` facts
    /// and the `tool_call` / `tool_result` facts of tools invoked in that
    /// run's call context. The identity is derived from the run identity
    /// (`run:<run_id>`), so facts of concurrent runs and instances stay
    /// isolated and every run stream rebuilds in deterministic per-stream
    /// sequence order.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when the derived stream
    /// identity exceeds [`EventStreamId::MAX_BYTES`].
    pub fn run_event_stream(run: &RunId) -> Result<EventStreamId, RuntimeError> {
        run_event_stream(run.as_str())
    }

    /// Returns the runtime-owned durable event stream identity used for tool
    /// facts invoked outside any run.
    ///
    /// Each app instance owns this stream (`instance:tools`) independently, so
    /// direct [`RuntimeHandle::invoke_tool`] facts stay isolated per instance.
    pub fn tool_event_stream() -> Result<EventStreamId, RuntimeError> {
        tool_event_stream()
    }

    /// Appends one durable `eventlog/v1` semantic event to a stream of a live
    /// app instance.
    ///
    /// The instance must be registered, live, not stopped and have an open
    /// kernel scope; unknown instances reject with
    /// [`RuntimeErrorCode::InstanceNotFound`] and stopped instances with
    /// [`RuntimeErrorCode::InstanceStopped`]. The runtime-owned
    /// [`EventLogService`] then validates the closed semantic kind, labels and
    /// bounded payload fail-closed, assigns the next per-stream
    /// [`EventSequence`] and global `LogEventId` atomically, persists the entry
    /// through the configured store and returns the owned entry.
    ///
    /// Token deltas, output stream chunks, tool progress and transient
    /// `RunEvent` updates are not `EventLogKind` variants and cannot be
    /// appended. Stopping the instance removes this append authority while the
    /// already persisted durable entries remain readable through
    /// [`RuntimeHandle::read_events`], [`RuntimeHandle::latest_event_sequence`],
    /// [`RuntimeHandle::event_stream_metadata`] and
    /// [`RuntimeHandle::list_event_streams`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InstanceNotFound`] or
    /// [`RuntimeErrorCode::InstanceStopped`] for an unknown or stopped
    /// instance, [`RuntimeErrorCode::EventLogInvalid`] for invalid payloads or
    /// labels, [`RuntimeErrorCode::EventLogFull`] when a configured quota is
    /// exhausted and [`RuntimeErrorCode::EventLogUnavailable`] when the store
    /// cannot persist the entry.
    pub fn append_event(
        &self,
        instance: &AppInstanceId,
        stream: &EventStreamId,
        kind: EventLogKind,
    ) -> Result<EventLogEntry, RuntimeError> {
        let live = self.instance(instance)?;
        if live.is_stopped() || live.scope.is_closed() {
            return Err(instance_stopped(&live));
        }
        self.inner.state.event_log.append(&live.id, stream, kind)
    }

    /// Reads one bounded page of durable events strictly after `after` from a
    /// stream owned by `instance`.
    ///
    /// Reading is not gated on instance liveness: durable entries remain
    /// readable after the owning instance stops or the runtime is recreated
    /// over the same durable store. Entries are returned in ascending
    /// sequence order and never exceed `limit`, which must be between one and
    /// the configured maximum read size. An unknown instance or stream yields
    /// an empty page.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `limit` is zero or
    /// exceeds the configured maximum read size.
    pub fn read_events(
        &self,
        instance: &AppInstanceId,
        stream: &EventStreamId,
        after: Option<EventSequence>,
        limit: usize,
    ) -> Result<Vec<EventLogEntry>, RuntimeError> {
        self.inner
            .state
            .event_log
            .read_events(instance, stream, after, limit)
    }

    /// Returns the latest durable sequence stored for one stream, or `None`
    /// when the stream has no durable entries in the runtime event log.
    ///
    /// This read remains available after the owning instance stops or across
    /// runtime recreation over the same durable store.
    pub fn latest_event_sequence(
        &self,
        instance: &AppInstanceId,
        stream: &EventStreamId,
    ) -> Option<EventSequence> {
        self.inner.state.event_log.latest_sequence(instance, stream)
    }

    /// Returns metadata for one durable event stream, or `None` when it has no
    /// stored entries.
    ///
    /// This read remains available after the owning instance stops or across
    /// runtime recreation over the same durable store.
    pub fn event_stream_metadata(
        &self,
        instance: &AppInstanceId,
        stream: &EventStreamId,
    ) -> Option<EventLogStreamMetadata> {
        self.inner.state.event_log.stream_metadata(instance, stream)
    }

    /// Lists metadata for every durable stream of one app instance in stream
    /// identity order.
    ///
    /// The result is bounded by the event log stream quota and remains
    /// available after the owning instance stops or across runtime recreation
    /// over the same durable store.
    pub fn list_event_streams(&self, instance: &AppInstanceId) -> Vec<EventLogStreamMetadata> {
        self.inner.state.event_log.list_streams(instance)
    }

    /// Returns every retained structured diagnostic record in sequence order.
    ///
    /// The runtime owns one bounded in-memory log sink sized by
    /// [`Runtime::DEFAULT_LOG_CAPACITY`] or [`Runtime::with_log_capacity`].
    /// Records are produced only by `freya.log` calls accepted from live
    /// app/private-plugin packages and carry the Rust-derived app, instance,
    /// optional run and plugin identities. Logging needs no capability grant.
    /// Reading does not remove records; use
    /// [`RuntimeHandle::drain_log_records`] or
    /// [`RuntimeHandle::clear_log_records`] to free capacity. Records remain
    /// readable after their app instance stops and until they are drained,
    /// cleared or the runtime is dropped. Log records are in-memory
    /// diagnostics and never durable EventLog entries.
    pub fn log_records(&self) -> Vec<RuntimeLogRecord> {
        self.inner.state.logs.records()
    }

    /// Returns up to `limit` retained diagnostic records whose sequence is
    /// strictly greater than `after_sequence`, in ascending sequence order.
    ///
    /// Pass `0` to start from the oldest retained record and pass the last
    /// returned record's sequence to resume without duplicating or skipping
    /// records while they remain retained. `limit == 0` returns an empty
    /// page. Reading does not remove records.
    pub fn log_records_after(&self, after_sequence: u64, limit: usize) -> Vec<RuntimeLogRecord> {
        self.inner.state.logs.records_after(after_sequence, limit)
    }

    /// Removes and returns every retained diagnostic record in sequence
    /// order, freeing sink capacity for later `freya.log` calls.
    ///
    /// The runtime log sequence is not reset: the next accepted record keeps
    /// increasing and never reuses a drained sequence.
    pub fn drain_log_records(&self) -> Vec<RuntimeLogRecord> {
        self.inner.state.logs.drain()
    }

    /// Removes every retained diagnostic record, frees sink capacity and
    /// returns how many records were removed.
    ///
    /// The runtime log sequence is not reset: the next accepted record keeps
    /// increasing and never reuses a cleared sequence.
    pub fn clear_log_records(&self) -> usize {
        self.inner.state.logs.clear()
    }

    /// Returns how many diagnostic records the bounded runtime log sink
    /// currently retains.
    pub fn log_record_count(&self) -> usize {
        self.inner.state.logs.count()
    }

    /// Returns the configured maximum number of diagnostic records the
    /// runtime log sink may retain.
    pub fn log_capacity(&self) -> usize {
        self.inner.state.logs.capacity()
    }

    fn instance(&self, id: &AppInstanceId) -> Result<Arc<AppInstance>, RuntimeError> {
        lock(&self.inner.state.instances)
            .get(id.as_name())
            .cloned()
            .ok_or_else(|| {
                RuntimeError::new(
                    RuntimeErrorCode::InstanceNotFound,
                    format!("app instance {id} is not running"),
                )
            })
    }
}

fn start_error(error: KernelError) -> RuntimeError {
    if let KernelError::PluginLoadFailed { source, .. } = &error {
        if let KernelError::AdapterFailed {
            adapter,
            code,
            message,
        } = source.as_ref()
        {
            if *adapter == RUNTIME_UI_ADAPTER
                && (*code == UI_SLOT_UNAUTHORIZED_CODE || *code == UI_CONTRIBUTION_DUPLICATE_CODE)
            {
                return RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    format!("{code}: {message}"),
                );
            }
        }
    }
    error.into()
}

fn spawn_render_actor(
    state: &RuntimeState,
    instance: &Arc<AppInstance>,
) -> Result<(), RuntimeError> {
    let notify = instance.ui.render_notify();
    let shutdown = instance.ui.subscribe_render_shutdown();
    let weak = Arc::downgrade(instance);
    let result = state.host.spawn(async move {
        render_actor(weak, notify, shutdown).await;
    });
    match result {
        Ok(receiver) => {
            drop(receiver);
            Ok(())
        }
        Err(error) => Err(RuntimeError::new(
            RuntimeErrorCode::LuaFailed,
            format!("starting the UI render task failed: {error}"),
        )),
    }
}

/// Drains every runnable Lua view render for one app instance.
///
/// The task is woken by invalidations and action triggers through a single
/// coalescing [`Notify`] permit, renders one job at a time in scheduler order,
/// and exits when the coordinator closes or the instance is dropped. It holds
/// only a weak instance reference between iterations, so a stopped instance
/// and its realms are released even while this task is parked.
async fn render_actor(
    instance: Weak<AppInstance>,
    notify: Arc<Notify>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = notify.notified() => {}
        }
        loop {
            let Some(active) = instance.upgrade() else {
                return;
            };
            if active.is_stopped() {
                if let Some(epoch) = active.ui.scheduler().settle_if_idle() {
                    active.ui.settle_render_epoch(epoch);
                }
                break;
            }
            let job = match active.ui.scheduler().next_job() {
                Some(job) => job,
                None => match active.ui.scheduler().settle_if_idle() {
                    Some(epoch) => {
                        active.ui.settle_render_epoch(epoch);
                        break;
                    }
                    None => continue,
                },
            };
            let result = render_lua_view(&active, &job).await;
            let _outcome = active.ui.scheduler().complete_host_value(
                job,
                result,
                &active.ui.limits(),
                active.ui.assets(),
            );
        }
    }
}

async fn render_lua_view(
    instance: &Arc<AppInstance>,
    job: &UiRenderJob,
) -> Result<HostValue, RuntimeError> {
    let target = instance.ui.target(job.contribution_id()).ok_or_else(|| {
        RuntimeError::new(
            RuntimeErrorCode::LuaFailed,
            format!(
                "the UI view `{}` has no committed Lua render target",
                job.contribution_id()
            ),
        )
    })?;
    let factory = instance
        .package_factory(target.plugin_id())
        .ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::LuaFailed,
                format!(
                    "the plugin {} for view `{}` is not mounted",
                    target.plugin_id(),
                    target.view_id()
                ),
            )
        })?;
    let runtime = factory
        .active_runtime_for_generation(target.generation())
        .filter(|runtime| runtime.plugin_id() == target.plugin_id())
        .ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::LuaFailed,
                format!(
                    "the plugin {} generation for view `{}` is not active",
                    target.plugin_id(),
                    target.view_id()
                ),
            )
        })?;
    // Read-only render context map: `instance`, `view`, `slot` and `plugin`
    // string fields. Callbacks receive a fresh Lua table and may ignore it.
    let context_values = HostValue::map([
        (
            "instance".to_owned(),
            HostValue::String(instance.id.as_str().to_owned()),
        ),
        (
            "view".to_owned(),
            HostValue::String(target.view_id().to_owned()),
        ),
        (
            "slot".to_owned(),
            HostValue::String(target.slot().as_str().to_owned()),
        ),
        (
            "plugin".to_owned(),
            HostValue::String(target.plugin_id().as_str().to_owned()),
        ),
    ]);
    let context = instance
        .base_context
        .clone()
        .with_plugin(target.plugin_id().as_str())
        .with_activation_generation(activation_generation_token(target.generation()))
        .with_cancellation(Cancellation::new());
    runtime
        .render_view(target.view_id(), context_values, &context)
        .await
        .map_err(|error| {
            RuntimeError::new(
                RuntimeErrorCode::LuaFailed,
                format!("rendering view `{}` failed: {error}", target.view_id()),
            )
        })
}

/// Releases a one-shot Lua job work callback when its queued or running work
/// closure is dropped.
///
/// A queued cancellation drops the work closure, and a completed, failed or
/// cancelled running work future drops its lease, so the owning realm registry
/// entry is removed and the Lua function is collectible instead of remaining
/// reachable until realm close. Dropping the lease never blocks and ignores a
/// closed realm, whose callback registry is already cleared during teardown.
struct JobCallbackLease {
    runtime: Arc<LuaPackageRuntime>,
    callback: CallbackId,
}

impl Drop for JobCallbackLease {
    fn drop(&mut self) {
        self.runtime.release_callback(self.callback);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn instance_stopped(instance: &AppInstance) -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorCode::InstanceStopped,
        format!("app instance {} has stopped", instance.id),
    )
}

fn log_rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::LogRejected, message)
}

fn ui_action_rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::UiActionRejected, message)
}

fn required_interaction_identity<'a>(
    value: Option<&'a str>,
    kind: &str,
) -> Result<&'a str, RuntimeError> {
    match value {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(interaction_rejected(format!(
            "an interaction request requires a caller {kind} identity"
        ))),
    }
}

fn capability_denied(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::CapabilityDenied, message)
}

fn required_capability_identity<'a>(
    value: Option<&'a str>,
    kind: &str,
) -> Result<&'a str, RuntimeError> {
    match value {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(capability_denied(format!(
            "a capability check requires a caller {kind} identity"
        ))),
    }
}

/// Encodes one activation generation as the opaque text attached to a
/// [`CallContext`]. The runtime owns and compares this spelling; Lua never
/// sees or supplies it.
pub(crate) fn activation_generation_token(generation: Generation) -> String {
    generation.to_string()
}

/// Builds the delegated [`CallPrincipal`] the runtime attaches to a callee
/// callback for one original caller subject.
pub(crate) fn call_principal_from_subject(subject: &CapabilitySubject) -> CallPrincipal {
    CallPrincipal::new(
        subject.app_id().as_str(),
        subject.instance_id().as_str(),
        subject.plugin_id().as_str(),
        activation_generation_token(subject.generation()),
        subject.scope_id().to_string(),
    )
}

/// Builds the Rust-owned callee context for one cross-realm Lua service call.
///
/// The context names the provider activation for lifecycle, UI ownership,
/// logging, interaction and job binding, carries the caller run identity and
/// cancellation token, and attaches the original caller subject as the
/// delegated capability principal so the provider's own grants are never used
/// for capability checks.
pub(crate) fn service_callee_context(
    instance: &AppInstance,
    provider: &PluginId,
    provider_generation: Generation,
    delegation: &CapabilitySubject,
    caller_context: &CallContext,
) -> CallContext {
    let mut context = instance
        .base_context
        .clone()
        .with_plugin(provider.as_str())
        .with_activation_generation(activation_generation_token(provider_generation))
        .with_delegated_principal(call_principal_from_subject(delegation));
    if let Some(run_id) = caller_context.run_id() {
        context = context.with_run(run_id);
    }
    context.with_cancellation(caller_context.cancellation().clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CapabilityRequest;
    use crate::interaction::{ApprovalDecision, InteractionKind};
    use crate::run_events::RunEventStreamOutcome;
    use crate::ui::{
        ClaimActivation, UiActionBinding, UiActionBindings, UiAssetPixels, UiContributionId, UiKey,
        UiNode, UiSlot, UiStyle, UiTree, UiViewSnapshot,
    };
    use freya_capabilities::{FileStorageBackend, ScriptedGate, ScriptedGenerator, StorageLimits};
    use freya_kernel::Generation;
    use freya_lua_host::LuaViewRegistration;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Duration;

    fn test_runtime() -> Runtime {
        let generator = match ScriptedGenerator::with_text("scripted/model", "hi") {
            Ok(generator) => generator,
            Err(error) => panic!("{error}"),
        };
        Runtime::new(Provider::new(Arc::new(generator)))
    }

    fn simple_app(name: &str) -> LuaPackage {
        LuaPackage::new(name, "1.0.0").with_source(freya_lua_host::PackageSource::inline(
            r#"freya.app.command("run", function() return { ready = true } end)"#,
            "@lua.test/init.lua",
        ))
    }

    fn ui_text_view(id: &str) -> UiViewSnapshot {
        UiViewSnapshot::new(
            UiContributionId::from(id),
            UiSlot::Main,
            Some("Test".to_owned()),
            UiTree::new(UiNode::Text {
                key: UiKey::new("root"),
                text: "hello".to_owned(),
                style: UiStyle::default(),
            }),
        )
    }

    fn first_action_token(tree: &UiTree) -> UiActionToken {
        fn walk(node: &UiNode) -> Option<UiActionToken> {
            match node {
                UiNode::Column { children, .. }
                | UiNode::Row { children, .. }
                | UiNode::Panel { children, .. }
                | UiNode::Scroll { children, .. } => children.iter().find_map(walk),
                UiNode::Button { action, .. }
                | UiNode::TextInput { action, .. }
                | UiNode::Select { action, .. }
                | UiNode::Checkbox { action, .. } => Some(*action),
                UiNode::Spacer { .. }
                | UiNode::Divider { .. }
                | UiNode::Text { .. }
                | UiNode::Image { .. } => None,
            }
        }
        walk(tree.root()).unwrap_or_else(|| panic!("the test view tree has no action node"))
    }

    fn action_binding(
        instance: &AppInstance,
        plugin: &'static str,
        revision: u64,
    ) -> UiActionBinding {
        UiActionBinding::new(
            instance.id.clone(),
            instance.scope.id(),
            PluginId::new(plugin),
            Generation::allocate(),
            UiContributionId::from("chat.main"),
            "send",
            revision,
        )
    }

    fn registered_instance(state: &RuntimeState, id: &AppInstanceId) -> Arc<AppInstance> {
        lock(&state.instances)
            .get(id.as_name())
            .cloned()
            .unwrap_or_else(|| panic!("the app instance is not registered"))
    }

    fn current_thread_session() -> tokio::runtime::Runtime {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(session) => session,
            Err(error) => panic!("the test runtime could not start: {error}"),
        }
    }

    struct CountingWaker {
        count: AtomicUsize,
    }

    impl CountingWaker {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                count: AtomicUsize::new(0),
            })
        }

        fn waker(self: &Arc<Self>) -> Waker {
            Waker::from(Arc::clone(self))
        }

        fn count(&self) -> usize {
            self.count.load(Ordering::Relaxed)
        }
    }

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            let _previous = self.count.fetch_add(1, Ordering::Relaxed);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let _previous = self.count.fetch_add(1, Ordering::Relaxed);
        }
    }

    const UI_ACTION_SOURCE: &str = r#"
local count = 0
freya.context.register_service("lua.ui.counter", function()
    return { count = count }
end)
freya.ui.view("chat.main", { slot = "main", title = "Chat" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "count", text = "count " .. count },
            { type = "button", key = "send", label = "Send", action = "send" }
        }
    }
end)
freya.ui.action("chat.main", "send", function(arguments)
    count = count + 1
    return { count = count, text = arguments.text }
end)
freya.ui.action("chat.main", "explode", function()
    error("action exploded")
end)
"#;

    const UI_PANEL_SOURCE: &str = r#"
local toggles = 0
freya.context.register_service("lua.ui.panel.counter", function()
    return { count = toggles }
end)
freya.ui.view("panel.main", { slot = "panel", title = "Panel" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "toggle", text = "panel " .. toggles },
            { type = "button", key = "toggle.button", label = "Toggle", action = "toggle" }
        }
    }
end)
freya.ui.action("panel.main", "toggle", function()
    toggles = toggles + 1
    return { count = toggles }
end)
"#;

    fn ui_action_app(name: &str) -> LuaPackage {
        LuaPackage::new(name, "1.0.0")
            .provide("lua.ui.counter")
            .with_source(freya_lua_host::PackageSource::inline(
                UI_ACTION_SOURCE,
                format!("@{name}/init.lua"),
            ))
    }

    fn ui_panel_plugin() -> LuaPackage {
        LuaPackage::new("lua.ui.panel", "1.0.0")
            .provide("lua.ui.panel.counter")
            .with_source(freya_lua_host::PackageSource::inline(
                UI_PANEL_SOURCE,
                "@lua.ui.panel/init.lua",
            ))
    }

    fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{context}: {error}"),
        }
    }

    fn expect_err<T, E>(result: Result<T, E>, context: &str) -> E {
        match result {
            Ok(_) => panic!("{context}: expected an error"),
            Err(error) => error,
        }
    }

    fn start_ui_app(
        runtime: &Runtime,
        session: &tokio::runtime::Runtime,
        app: LuaPackage,
        plugins: Vec<LuaPackage>,
    ) -> (AppInstanceId, Arc<AppInstance>) {
        let state = Arc::clone(&runtime.handle.inner.state);
        let instance_id = expect_ok(
            session.block_on(runtime.start_app(app, plugins)),
            "start_app",
        );
        let instance = registered_instance(&state, &instance_id);
        (instance_id, instance)
    }

    fn ui_snapshot(instance: &AppInstance) -> UiSnapshot {
        instance.ui.snapshot()
    }

    fn ui_revision(instance: &AppInstance) -> u64 {
        instance.ui.scheduler().revision()
    }

    fn ui_is_dirty(instance: &AppInstance, contribution: &str) -> bool {
        instance
            .ui
            .scheduler()
            .is_dirty(&UiContributionId::from(contribution))
    }

    fn ui_mark_dirty(instance: &AppInstance, contribution: &str) -> bool {
        instance
            .ui
            .scheduler()
            .mark_dirty(&UiContributionId::from(contribution))
    }

    fn publish_ui_view(instance: &AppInstance, contribution: &str) -> u64 {
        let contribution_id = UiContributionId::from(contribution);
        let _revoked = instance
            .ui
            .scheduler()
            .with_bindings_for_test(|actions| actions.revoke_contribution(&contribution_id));
        instance
            .ui
            .scheduler()
            .test_publish_view(ui_text_view(contribution))
    }

    fn issue_binding_token(instance: &AppInstance, binding: UiActionBinding) -> UiActionToken {
        instance
            .ui
            .scheduler()
            .with_bindings_for_test(|actions| actions.issue(binding))
    }

    fn authorize_binding(
        instance: &AppInstance,
        token: UiActionToken,
        revision: u64,
    ) -> Result<UiActionBinding, RuntimeError> {
        instance
            .ui
            .scheduler()
            .with_bindings_for_test(|actions| actions.authorize(token, &instance.id, revision))
    }

    fn revoke_token_for_test(
        instance: &AppInstance,
        revoke: impl FnOnce(&mut UiActionBindings) -> usize,
    ) -> usize {
        instance.ui.scheduler().with_bindings_for_test(revoke)
    }

    fn app_plugin_id(instance: &AppInstance) -> PluginId {
        instance.app_plugin_id()
    }

    fn package_runtime(factory: &LuaPluginFactory) -> Arc<LuaPackageRuntime> {
        match factory.package_runtime() {
            Some(runtime) => runtime,
            None => panic!("the package has no active Lua runtime"),
        }
    }

    fn issue_ui_action_token(
        instance: &AppInstance,
        plugin_id: PluginId,
        generation: Generation,
        contribution: &str,
        action: &str,
        revision: u64,
    ) -> UiActionToken {
        let binding = UiActionBinding::new(
            instance.id.clone(),
            instance.scope.id(),
            plugin_id,
            generation,
            UiContributionId::from(contribution),
            action,
            revision,
        );
        issue_binding_token(instance, binding)
    }

    fn dispatch_action(
        runtime: &Runtime,
        session: &tokio::runtime::Runtime,
        token: UiActionToken,
        text: &str,
    ) -> Result<(), RuntimeError> {
        let request = UiActionRequest::new(
            token,
            HostValue::map([("text".to_owned(), HostValue::String(text.to_owned()))]),
        );
        session.block_on(runtime.dispatch_ui_action(request))
    }

    fn ui_counter(
        runtime: &Runtime,
        session: &tokio::runtime::Runtime,
        instance: &AppInstanceId,
        service: &str,
    ) -> i64 {
        let value = expect_ok(
            session.block_on(runtime.call_service(instance, service, HostValue::Null)),
            "the counter service did not answer",
        );
        match value.get("count").and_then(HostValue::as_i64) {
            Some(count) => count,
            None => panic!("the counter service returned no integer count: {value:?}"),
        }
    }

    fn expect_stopped_snapshot_waiter<F>(
        waiter: &mut std::pin::Pin<Box<F>>,
        waker: &Waker,
        label: &str,
    ) -> RuntimeError
    where
        F: std::future::Future<Output = Result<UiSnapshot, RuntimeError>>,
    {
        let mut context = Context::from_waker(waker);
        match waiter.as_mut().poll(&mut context) {
            Poll::Ready(Err(error)) => error,
            Poll::Ready(Ok(snapshot)) => panic!(
                "{label}: a stopped instance must not deliver snapshot revision {}",
                snapshot.revision()
            ),
            Poll::Pending => panic!("{label}: the stopped waiter stayed parked"),
        }
    }

    #[test]
    fn atomic_realm_blocking_prevents_mutual_check_then_set_deadlocks() {
        let registry = RealmBlockRegistry::new();
        let first = PluginId::new("lua.realm.block.a");
        let second = PluginId::new("lua.realm.block.b");
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = [
            (first.clone(), second.clone()),
            (second.clone(), first.clone()),
        ]
        .into_iter()
        .map(|(executing, target)| {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                registry.try_block(&executing, std::slice::from_ref(&target))
            })
        })
        .collect();
        let outcomes: Vec<_> = handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| panic!("blocking thread panicked"))
            })
            .collect();
        let successes = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
        let failures = outcomes.iter().filter(|outcome| outcome.is_err()).count();
        assert_eq!(
            successes, 1,
            "exactly one realm may mark itself blocked first"
        );
        assert_eq!(
            failures, 1,
            "the conflicting realm must be rejected atomically"
        );
        drop(outcomes);
        assert!(!registry.is_blocked(&first));
        assert!(!registry.is_blocked(&second));
    }

    #[test]
    fn providers_are_ordered_before_their_dependents() {
        let app = LuaPackage::new("app", "1.0.0").require("svc");
        let plugin = LuaPackage::new("plugin", "1.0.0").provide("svc");
        let ordered = match order_packages(app, vec![plugin]) {
            Ok(ordered) => ordered,
            Err(error) => panic!("{error}"),
        };
        assert_eq!(ordered.len(), 2);
        assert!(!ordered[0].1, "the provider plugin mounts first");
        assert!(ordered[1].1, "the app mounts second");
    }

    #[test]
    fn a_required_service_cycle_is_rejected_before_mounting() {
        let app = LuaPackage::new("app", "1.0.0")
            .provide("app.svc")
            .require("plugin.svc");
        let plugin = LuaPackage::new("plugin", "1.0.0")
            .provide("plugin.svc")
            .require("app.svc");
        let error = match order_packages(app, vec![plugin]) {
            Ok(_) => panic!("expected a cycle error"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    }

    #[test]
    fn without_provider_runs_ui_apps_and_rejects_model_operations_as_unsupported() {
        use purr_kit::inference::{DecisionRequest, EmbedRequest, ModelRef, ModelRequest};

        const NO_PROVIDER_SOURCE: &str = r#"
freya.app.command("chat", function()
    return freya.llm.generate({ prompt = "hello", model = "unavailable/model" })
end)
freya.ui.view("no.provider.main", { slot = "main", title = "No provider" }, function()
    return {
        type = "text",
        key = "ready",
        text = "ready"
    }
end)
"#;
        let runtime = Runtime::without_provider();
        let session = current_thread_session();
        let app = LuaPackage::new("lua.no.provider", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(NO_PROVIDER_SOURCE, "@lua.no.provider/init.lua"),
        );
        let (instance_id, instance) = start_ui_app(&runtime, &session, app, Vec::new());
        let snapshot = ui_snapshot(&instance);
        assert_eq!(snapshot.revision(), 1);
        assert_eq!(snapshot.views().len(), 1);
        assert_eq!(
            snapshot.views()[0].contribution_id().as_str(),
            "no.provider.main"
        );

        let error = expect_err(
            session.block_on(runtime.run(&instance_id, "chat", HostValue::Null)),
            "a model command on a provider-less runtime",
        );
        assert_eq!(error.code(), RuntimeErrorCode::LuaFailed);
        assert!(
            error.message().contains("Unsupported")
                && error
                    .message()
                    .contains("this provider serves no generation operations"),
            "the model failure must keep the structured provider error: {}",
            error.message()
        );

        let provider = &runtime.handle.inner.state.provider;
        let model = expect_ok(ModelRef::new("unavailable/model"), "model reference");
        let generation = expect_err(
            session.block_on(provider.generate(&model, ModelRequest::default())),
            "provider generation",
        );
        assert_eq!(generation.kind, purr_kit::ErrorKind::Unsupported);
        let embedding = expect_err(
            session.block_on(provider.embed(&model, EmbedRequest::default())),
            "provider embedding",
        );
        assert_eq!(embedding.kind, purr_kit::ErrorKind::Unsupported);
        let decision = expect_err(
            session.block_on(provider.decide(&model, DecisionRequest::default())),
            "provider decision",
        );
        assert_eq!(decision.kind, purr_kit::ErrorKind::Unsupported);

        let report = expect_ok(
            session.block_on(runtime.stop_app(&instance_id)),
            "stopping the provider-less app",
        );
        assert!(report.scope_closed());
    }

    #[test]
    fn dropping_the_start_future_mid_mount_removes_the_instance_plugins_and_scope() {
        use std::task::{Context, Poll, Waker};

        let generator = match ScriptedGenerator::with_text("scripted/model", "hi") {
            Ok(generator) => generator,
            Err(error) => panic!("{error}"),
        };
        let runtime = Runtime::new(Provider::new(Arc::new(generator)));
        let state = Arc::clone(&runtime.handle.inner.state);
        let app = LuaPackage::new("lua.dropped", "1.0.0")
            .require("missing.drop.service")
            .with_source(freya_lua_host::PackageSource::inline(
                r#"freya.app.command("run", function() return { ready = true } end)"#,
                "@lua.dropped/init.lua",
            ));

        let handle = runtime.handle();
        let mut start = Box::pin(handle.start_app(app, Vec::new()));
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        assert!(
            matches!(start.as_mut().poll(&mut context), Poll::Pending),
            "the first poll must only start the mount"
        );
        let (scope, instance) = {
            let instances = lock(&state.instances);
            let instance = instances
                .values()
                .next()
                .unwrap_or_else(|| panic!("the mount did not register its instance"));
            (instance.scope.id(), Arc::clone(instance))
        };
        let revision = publish_ui_view(&instance, "chat.main");
        assert_eq!(revision, 1);
        let action_token = issue_binding_token(
            &instance,
            action_binding(&instance, "lua.dropped", revision),
        );
        assert!(
            authorize_binding(&instance, action_token, revision).is_ok(),
            "the issued action token must authorize before the start future is dropped"
        );
        assert!(
            !state.kernel.snapshot().plugins().is_empty(),
            "the mount must have started a plugin record before it is dropped"
        );

        drop(start);

        assert!(
            lock(&state.instances).is_empty(),
            "a dropped start future must remove its instance"
        );
        assert!(
            ui_snapshot(&instance).views().is_empty(),
            "a dropped start future must clear committed UI views"
        );
        assert_eq!(
            ui_revision(&instance),
            2,
            "clearing the dropped start future's UI store is a commit"
        );
        match authorize_binding(&instance, action_token, revision) {
            Ok(_) => panic!("a dropped start future must revoke issued UI action tokens"),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected),
        }
        assert!(
            state.kernel.snapshot().plugins().is_empty(),
            "a dropped start future must revoke every mounted plugin"
        );
        assert!(
            state.kernel.scope().find_scope(scope).is_err(),
            "a dropped start future must close the app scope"
        );
        let dropped_subject = CapabilitySubject::new(
            KernelName::from_string("lua.dropped".to_owned()),
            instance.id.clone(),
            PluginId::new("lua.dropped"),
            Generation::allocate(),
            scope,
        );
        let revoked = expect_err(
            state
                .capabilities
                .check(&dropped_subject, &CapabilityRequest::ToolCall),
            "a dropped start future must revoke broker authority",
        );
        assert_eq!(revoked.code(), RuntimeErrorCode::CapabilityRevoked);
    }

    #[test]
    fn invoking_a_tool_on_a_stopped_instance_rejects_before_lua_runs() {
        const STOPPED_TOOL_SOURCE: &str = r#"
local calls = 0
freya.context.register_service("lua.stop.count", function()
    return { calls = calls }
end)
freya.tools.register({
    name = "tick",
    description = "Count one callback",
    input_schema = { type = "object" }
}, function()
    calls = calls + 1
    return { calls = calls }
end)
"#;
        let runtime = test_runtime();
        let session = current_thread_session();
        let app = LuaPackage::new("lua.stop.tool", "1.0.0")
            .provide("lua.stop.count")
            .with_source(freya_lua_host::PackageSource::inline(
                STOPPED_TOOL_SOURCE,
                "@lua.stop.tool/init.lua",
            ));
        let (instance_id, instance) = start_ui_app(&runtime, &session, app, Vec::new());
        let _subject = expect_ok(
            runtime.declare_plugin_capabilities(
                &instance_id,
                "lua.stop.tool",
                CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
            ),
            "declare stopped tool activation",
        );
        let _grant = expect_ok(
            runtime.approve_plugin_capabilities(
                &instance_id,
                "lua.stop.tool",
                [CapabilityGrant::ToolCall],
            ),
            "approve stopped tool activation",
        );

        instance.stopped.store(true, Ordering::Release);
        let stopped = expect_err(
            session.block_on(runtime.invoke_tool(
                &instance_id,
                "tick",
                HostValue::map([("ignored".to_owned(), HostValue::Integer(1))]),
            )),
            "invoking a tool on a stopped instance",
        );
        assert_eq!(stopped.code(), RuntimeErrorCode::InstanceStopped);

        instance.stopped.store(false, Ordering::Release);
        let count = expect_ok(
            session.block_on(runtime.call_service(&instance_id, "lua.stop.count", HostValue::Null)),
            "reading the stopped tool counter",
        );
        assert_eq!(
            count.get("calls").and_then(HostValue::as_i64),
            Some(0),
            "a rejected stopped-instance call must not execute the Lua callback"
        );
        let _report = expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn stopping_and_aborting_an_instance_revoke_its_broker_grants() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();

        let (stopped_id, _stopped) =
            start_ui_app(&runtime, &session, simple_app("lua.cap.stop"), Vec::new());
        let stopped_subject = expect_ok(
            runtime.declare_plugin_capabilities(
                &stopped_id,
                "lua.cap.stop",
                CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
            ),
            "declare stop activation",
        );
        let _grant = expect_ok(
            runtime.approve_plugin_capabilities(
                &stopped_id,
                "lua.cap.stop",
                [CapabilityGrant::ToolCall],
            ),
            "approve stop activation",
        );
        expect_ok(
            state
                .capabilities
                .check(&stopped_subject, &CapabilityRequest::ToolCall),
            "stop activation grant is effective",
        );
        let _report = expect_ok(session.block_on(runtime.stop_app(&stopped_id)), "stop_app");
        let revoked = expect_err(
            state
                .capabilities
                .check(&stopped_subject, &CapabilityRequest::ToolCall),
            "stop_app must revoke broker authority",
        );
        assert_eq!(revoked.code(), RuntimeErrorCode::CapabilityRevoked);

        let (aborted_id, aborted) =
            start_ui_app(&runtime, &session, simple_app("lua.cap.abort"), Vec::new());
        let aborted_subject = expect_ok(
            runtime.declare_plugin_capabilities(
                &aborted_id,
                "lua.cap.abort",
                CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
            ),
            "declare abort activation",
        );
        let _grant = expect_ok(
            runtime.approve_plugin_capabilities(
                &aborted_id,
                "lua.cap.abort",
                [CapabilityGrant::ToolCall],
            ),
            "approve abort activation",
        );
        expect_ok(
            state
                .capabilities
                .check(&aborted_subject, &CapabilityRequest::ToolCall),
            "abort activation grant is effective",
        );
        let handle = runtime.handle();
        session.block_on(handle.abort_start(&aborted));
        let revoked = expect_err(
            state
                .capabilities
                .check(&aborted_subject, &CapabilityRequest::ToolCall),
            "abort_start must revoke broker authority",
        );
        assert_eq!(revoked.code(), RuntimeErrorCode::CapabilityRevoked);
    }

    #[test]
    fn aborting_an_instance_clears_ephemeral_storage_and_preserves_app_data() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "freya-runtime-storage-abort-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let backend = match FileStorageBackend::open(&root, StorageLimits::default()) {
            Ok(backend) => backend,
            Err(error) => panic!("opening storage failed: {error}"),
        };
        let runtime = Runtime::with_storage_backend(
            Provider::new(Arc::new(
                match ScriptedGenerator::with_text("scripted/model", "hi") {
                    Ok(generator) => generator,
                    Err(error) => panic!("{error}"),
                },
            )),
            Arc::new(backend),
        );
        let session = current_thread_session();
        let app = LuaPackage::new("lua.storage.abort", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                r#"
freya.app.command("set_app", function(input)
    return freya.storage.app.set(input.key, input.value)
end)
freya.app.command("set_instance", function(input)
    return freya.storage.instance.set(input.key, input.value)
end)
freya.app.command("get_app", function(input)
    return { found = freya.storage.app.exists(input.key), value = freya.storage.app.get(input.key) }
end)
freya.app.command("get_instance", function(input)
    return { found = freya.storage.instance.exists(input.key), value = freya.storage.instance.get(input.key) }
end)
"#,
                "@lua.storage.abort/init.lua",
            ),
        );
        let grant = |instance: &AppInstanceId| {
            let requests = CapabilityDeclaration::new([
                CapabilityRequest::Storage(crate::capability::StorageScope::App),
                CapabilityRequest::Storage(crate::capability::StorageScope::Instance),
            ]);
            let _subject = expect_ok(
                runtime.declare_plugin_capabilities(instance, "lua.storage.abort", requests),
                "declare storage capabilities",
            );
            let _grants = expect_ok(
                runtime.approve_plugin_capabilities(
                    instance,
                    "lua.storage.abort",
                    [
                        CapabilityGrant::Storage(crate::capability::StorageScope::App),
                        CapabilityGrant::Storage(crate::capability::StorageScope::Instance),
                    ],
                ),
                "approve storage capabilities",
            );
        };
        let instance_id = expect_ok(
            session.block_on(runtime.start_app(app.clone(), Vec::new())),
            "start_app",
        );
        grant(&instance_id);
        let input = HostValue::map([
            ("key".to_owned(), HostValue::String("k".to_owned())),
            ("value".to_owned(), HostValue::String("v".to_owned())),
        ]);
        for command in ["set_app", "set_instance"] {
            let outcome = expect_ok(
                session.block_on(runtime.run(&instance_id, command, input.clone())),
                command,
            );
            assert_eq!(outcome.value(), &HostValue::Bool(true));
        }
        let state = Arc::clone(&runtime.handle.inner.state);
        let instance = registered_instance(&state, &instance_id);
        let handle = runtime.handle();
        session.block_on(handle.abort_start(&instance));

        let fresh = expect_ok(
            session.block_on(runtime.start_app(app, Vec::new())),
            "restart app",
        );
        grant(&fresh);
        let app_state = expect_ok(
            session.block_on(runtime.run(&fresh, "get_app", input.clone())),
            "get_app",
        );
        assert_eq!(
            app_state.value().get("found"),
            Some(&HostValue::Bool(true)),
            "aborting an instance must preserve app-persistent data"
        );
        assert_eq!(
            app_state.value().get("value"),
            Some(&HostValue::String("v".to_owned()))
        );
        let instance_state = expect_ok(
            session.block_on(runtime.run(&fresh, "get_instance", input)),
            "get_instance",
        );
        assert_eq!(
            instance_state.value().get("found"),
            Some(&HostValue::Bool(false)),
            "aborting an instance must clear its ephemeral storage"
        );
        expect_ok(
            session.block_on(runtime.stop_app(&fresh)),
            "stop the fresh instance",
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dropping_a_start_future_clears_its_ephemeral_storage_and_preserves_app_data() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "freya-runtime-storage-drop-start-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let backend = match FileStorageBackend::open(&root, StorageLimits::default()) {
            Ok(backend) => backend,
            Err(error) => panic!("opening storage failed: {error}"),
        };
        let runtime = Runtime::with_storage_backend(
            Provider::new(Arc::new(
                match ScriptedGenerator::with_text("scripted/model", "hi") {
                    Ok(generator) => generator,
                    Err(error) => panic!("{error}"),
                },
            )),
            Arc::new(backend),
        );
        let state = Arc::clone(&runtime.handle.inner.state);
        let handle = runtime.handle();
        let app = LuaPackage::new("lua.storage.drop-start", "1.0.0")
            .require("missing.drop.service")
            .with_source(freya_lua_host::PackageSource::inline(
                r#"freya.app.command("run", function() return { ready = true } end)"#,
                "@lua.storage.drop-start/init.lua",
            ));
        let mut start = Box::pin(handle.start_app(app, Vec::new()));
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        assert!(matches!(start.as_mut().poll(&mut context), Poll::Pending));
        let instance = {
            let instances = lock(&state.instances);
            match instances.values().next() {
                Some(instance) => Arc::clone(instance),
                None => panic!("the mount did not register its instance"),
            }
        };
        let ephemeral = root
            .join("v1")
            .join("ephemeral")
            .join("lua.storage.drop-start")
            .join(instance.id.as_str());
        expect_ok(std::fs::create_dir_all(&ephemeral), "create ephemeral dir");
        let ephemeral_file = ephemeral.join("dummy");
        expect_ok(
            std::fs::write(&ephemeral_file, b"ephemeral"),
            "write ephemeral",
        );
        let persistent = root
            .join("v1")
            .join("persistent")
            .join("lua.storage.drop-start");
        expect_ok(
            std::fs::create_dir_all(&persistent),
            "create persistent dir",
        );
        let persistent_file = persistent.join("keep");
        expect_ok(
            std::fs::write(&persistent_file, b"persistent"),
            "write persistent",
        );

        drop(start);

        assert!(lock(&state.instances).is_empty());
        assert!(
            !ephemeral_file.exists(),
            "a dropped start must clear its ephemeral storage namespace"
        );
        assert!(
            persistent_file.exists(),
            "a dropped start must preserve app-persistent storage"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stopping_an_app_clears_its_committed_ui_views_and_advances_the_ui_revision() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();
        let instance_id =
            match session.block_on(runtime.start_app(simple_app("lua.ui-stop"), Vec::new())) {
                Ok(instance_id) => instance_id,
                Err(error) => panic!("the app did not start: {error}"),
            };
        let instance = registered_instance(&state, &instance_id);
        {
            let initial = ui_snapshot(&instance);
            assert_eq!(initial.revision(), 0);
            assert!(initial.views().is_empty());
            assert_eq!(initial.instance_id(), &instance_id);
            assert_eq!(publish_ui_view(&instance, "chat.main"), 1);
            let _changed = ui_mark_dirty(&instance, "chat.main");
        }

        let report = match session.block_on(runtime.stop_app(&instance_id)) {
            Ok(report) => report,
            Err(error) => panic!("the app did not stop: {error}"),
        };
        assert!(report.scope_closed());

        assert!(ui_snapshot(&instance).views().is_empty());
        assert_eq!(ui_snapshot(&instance).revision(), 2);
        assert_eq!(ui_revision(&instance), 2);
        assert!(!ui_is_dirty(&instance, "chat.main"));
    }

    #[test]
    fn aborting_a_started_app_clears_its_committed_ui_state() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();
        let instance_id =
            match session.block_on(runtime.start_app(simple_app("lua.ui-abort"), Vec::new())) {
                Ok(instance_id) => instance_id,
                Err(error) => panic!("the app did not start: {error}"),
            };
        let instance = registered_instance(&state, &instance_id);
        assert_eq!(publish_ui_view(&instance, "chat.main"), 1);
        let handle = runtime.handle();
        session.block_on(handle.abort_start(&instance));

        assert!(ui_snapshot(&instance).views().is_empty());
        assert_eq!(ui_revision(&instance), 2);
        assert!(lock(&state.instances).is_empty());
    }

    #[test]
    fn dropping_the_start_future_mid_mount_revokes_pending_interactions() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let app = LuaPackage::new("lua.interaction.drop-start", "1.0.0")
            .require("missing.drop.service")
            .with_source(freya_lua_host::PackageSource::inline(
                r#"freya.app.command("run", function() return { ready = true } end)"#,
                "@lua.interaction.drop-start/init.lua",
            ));
        let handle = runtime.handle();
        let mut start = Box::pin(handle.start_app(app, Vec::new()));
        let waker = Waker::noop();
        let mut start_context = Context::from_waker(waker);
        assert!(
            matches!(start.as_mut().poll(&mut start_context), Poll::Pending),
            "the first poll must only start the mount"
        );
        let instance = {
            let instances = lock(&state.instances);
            match instances.values().next() {
                Some(instance) => Arc::clone(instance),
                None => panic!("the mount did not register its instance"),
            }
        };
        let subject = CapabilitySubject::new(
            KernelName::from_string("lua.interaction.drop-start".to_owned()),
            instance.id.clone(),
            PluginId::new("lua.interaction.drop-start"),
            Generation::allocate(),
            instance.scope.id(),
        );
        let prompt = expect_ok(
            InteractionPrompt::new(InteractionKind::Approval, "Dropped start", HostValue::Null),
            "interaction prompt",
        );
        let interaction = expect_ok(
            instance
                .interactions
                .open(subject, None, prompt, &state.value_limits),
            "open synthetic interaction",
        );
        let token = match instance.interactions.pending().first() {
            Some(view) => view.token(),
            None => panic!("the synthetic interaction must be pending"),
        };
        let counter = CountingWaker::new();
        let wait_waker = counter.waker();
        let mut wait: Pin<Box<dyn Future<Output = Result<InteractionResolution, RuntimeError>>>> =
            Box::pin(interaction.wait());
        let mut wait_context = Context::from_waker(&wait_waker);
        assert!(
            matches!(wait.as_mut().poll(&mut wait_context), Poll::Pending),
            "the requester must park before the start is dropped"
        );

        drop(start);

        assert!(
            lock(&state.instances).is_empty(),
            "a dropped start future must remove its instance"
        );
        assert!(counter.count() > 0);
        match wait.as_mut().poll(&mut wait_context) {
            Poll::Ready(Err(error)) => {
                assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled)
            }
            other => panic!("expected a cancelled interaction wait, got {other:?}"),
        }
        assert!(instance.interactions.pending().is_empty());
        let response = InteractionResponse::new(token, ApprovalDecision::Approve, HostValue::Null);
        match runtime.resolve_interaction(&instance.id, response) {
            Ok(_) => panic!("a dropped start future must reject its interaction tokens"),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::InteractionRejected),
        }
    }

    #[test]
    fn aborting_a_started_app_revokes_and_wakes_pending_interactions() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();
        let instance_id = expect_ok(
            session.block_on(runtime.start_app(simple_app("lua.interaction-abort"), Vec::new())),
            "start_app",
        );
        let instance = registered_instance(&state, &instance_id);
        let subject = expect_ok(
            runtime.capability_subject(&instance_id, "lua.interaction-abort"),
            "app subject",
        );
        let context = CallContext::new()
            .with_app("lua.interaction-abort")
            .with_instance(instance_id.as_str())
            .with_plugin("lua.interaction-abort")
            .with_activation_generation(activation_generation_token(subject.generation()));
        let prompt = expect_ok(
            InteractionPrompt::new(InteractionKind::Approval, "Abort approval", HostValue::Null),
            "interaction prompt",
        );
        let interaction = expect_ok(
            runtime.request_interaction(&context, prompt),
            "request_interaction",
        );
        let request_id = interaction.request_id();
        let views = expect_ok(
            runtime.pending_interactions(&instance_id),
            "pending_interactions",
        );
        let token = match views.as_slice() {
            [view] if view.request_id() == request_id => view.token(),
            _ => panic!("expected one pending interaction view"),
        };
        let counter = CountingWaker::new();
        let wait_waker = counter.waker();
        let mut wait: Pin<Box<dyn Future<Output = Result<InteractionResolution, RuntimeError>>>> =
            Box::pin(interaction.wait());
        let mut wait_context = Context::from_waker(&wait_waker);
        assert!(
            matches!(wait.as_mut().poll(&mut wait_context), Poll::Pending),
            "the requester must park before aborting"
        );

        let handle = runtime.handle();
        session.block_on(handle.abort_start(&instance));

        assert!(counter.count() > 0);
        match wait.as_mut().poll(&mut wait_context) {
            Poll::Ready(Err(error)) => {
                assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled)
            }
            other => panic!("expected a cancelled interaction wait, got {other:?}"),
        }
        assert!(instance.interactions.pending().is_empty());
        let response = InteractionResponse::new(token, ApprovalDecision::Approve, HostValue::Null);
        match runtime.resolve_interaction(&instance_id, response) {
            Ok(_) => panic!("aborting the instance must reject its interaction tokens"),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::InteractionRejected),
        }
        assert!(lock(&state.instances).is_empty());
    }

    #[test]
    fn stopping_an_app_revokes_its_issued_ui_action_tokens() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();
        let instance_id =
            match session.block_on(runtime.start_app(simple_app("lua.actions-stop"), Vec::new())) {
                Ok(instance_id) => instance_id,
                Err(error) => panic!("the app did not start: {error}"),
            };
        let instance = registered_instance(&state, &instance_id);
        let token =
            issue_binding_token(&instance, action_binding(&instance, "lua.actions-stop", 1));
        assert!(authorize_binding(&instance, token, 1).is_ok());

        let report = match session.block_on(runtime.stop_app(&instance_id)) {
            Ok(report) => report,
            Err(error) => panic!("the app did not stop: {error}"),
        };
        assert!(report.scope_closed());

        match authorize_binding(&instance, token, 1) {
            Ok(_) => panic!("stopping an app must revoke its issued UI action tokens"),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected),
        }
    }

    #[test]
    fn aborting_a_started_app_revokes_its_issued_ui_action_tokens() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();
        let instance_id = match session
            .block_on(runtime.start_app(simple_app("lua.actions-abort"), Vec::new()))
        {
            Ok(instance_id) => instance_id,
            Err(error) => panic!("the app did not start: {error}"),
        };
        let instance = registered_instance(&state, &instance_id);
        let token =
            issue_binding_token(&instance, action_binding(&instance, "lua.actions-abort", 1));
        let handle = runtime.handle();
        session.block_on(handle.abort_start(&instance));

        match authorize_binding(&instance, token, 1) {
            Ok(_) => panic!("aborting a start must revoke its issued UI action tokens"),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected),
        }
        assert!(lock(&state.instances).is_empty());
    }

    #[test]
    fn app_instances_own_independent_ui_action_bindings() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();
        let first_id = match session
            .block_on(runtime.start_app(simple_app("lua.actions.first"), Vec::new()))
        {
            Ok(instance_id) => instance_id,
            Err(error) => panic!("the first app did not start: {error}"),
        };
        let second_id = match session
            .block_on(runtime.start_app(simple_app("lua.actions.second"), Vec::new()))
        {
            Ok(instance_id) => instance_id,
            Err(error) => panic!("the second app did not start: {error}"),
        };
        let first = registered_instance(&state, &first_id);
        let second = registered_instance(&state, &second_id);
        let first_token =
            issue_binding_token(&first, action_binding(&first, "lua.actions.first", 1));
        let second_token =
            issue_binding_token(&second, action_binding(&second, "lua.actions.second", 1));

        match authorize_binding(&second, first_token, 1) {
            Ok(_) => panic!("one instance must not authorize another instance's token"),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected),
        }
        if let Err(error) = session.block_on(runtime.stop_app(&first_id)) {
            panic!("the first app did not stop: {error}");
        }
        match authorize_binding(&first, first_token, 1) {
            Ok(_) => panic!("stopping an instance must revoke its own tokens"),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected),
        }
        assert!(
            authorize_binding(&second, second_token, 1).is_ok(),
            "stopping one instance must not revoke another instance's tokens"
        );
        if let Err(error) = session.block_on(runtime.stop_app(&second_id)) {
            panic!("the second app did not stop: {error}");
        }
    }

    #[test]
    fn app_instances_own_independent_ui_stores() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();
        let first_id =
            match session.block_on(runtime.start_app(simple_app("lua.ui.first"), Vec::new())) {
                Ok(instance_id) => instance_id,
                Err(error) => panic!("the first app did not start: {error}"),
            };
        let second_id =
            match session.block_on(runtime.start_app(simple_app("lua.ui.second"), Vec::new())) {
                Ok(instance_id) => instance_id,
                Err(error) => panic!("the second app did not start: {error}"),
            };
        let first = registered_instance(&state, &first_id);
        let second = registered_instance(&state, &second_id);
        assert_eq!(publish_ui_view(&first, "chat.main"), 1);

        assert_eq!(ui_snapshot(&first).revision(), 1);
        assert_eq!(ui_snapshot(&first).views().len(), 1);
        assert_eq!(ui_revision(&second), 0);
        assert!(ui_snapshot(&second).views().is_empty());
        assert_eq!(ui_snapshot(&second).instance_id(), &second_id);

        for id in [&first_id, &second_id] {
            if let Err(error) = session.block_on(runtime.stop_app(id)) {
                panic!("the app did not stop: {error}");
            }
        }
    }

    #[test]
    fn dropping_the_runtime_inside_an_async_context_shuts_the_host_executor_down() {
        let generator = match ScriptedGenerator::with_text("scripted/model", "hi") {
            Ok(generator) => generator,
            Err(error) => panic!("{error}"),
        };
        let session = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(session) => session,
            Err(error) => panic!("the test runtime could not start: {error}"),
        };
        session.block_on(async {
            let runtime = Runtime::new(Provider::new(Arc::new(generator)));
            drop(runtime);
        });
    }

    #[test]
    fn dropping_the_last_runtime_handle_on_the_host_executor_does_not_self_join() {
        let runtime = Runtime::without_provider();
        let handle = runtime.handle();
        let session = current_thread_session();
        let instance = match session
            .block_on(handle.start_app(simple_app("lua.executor.self-drop"), Vec::new()))
        {
            Ok(instance) => instance,
            Err(error) => panic!("the self-drop app did not start: {error}"),
        };
        let executor_finished = handle.inner.state.host.finished();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let job_handle = handle.clone();
        let spec = match JobSpec::new("self-drop", HostValue::Null) {
            Ok(spec) => spec,
            Err(error) => panic!("the self-drop job spec must be valid: {error}"),
        };
        let _job = match handle.submit_job(
            &instance,
            "lua.executor.self-drop",
            spec,
            move |_context, _input| {
                Box::pin(async move {
                    let _released = release_rx.await;
                    drop(job_handle);
                    let _sent = done_tx.send(());
                    Ok(HostValue::Null)
                })
            },
        ) {
            Ok(job) => job,
            Err(error) => panic!("the self-drop job was not accepted: {error}"),
        };
        drop(handle);
        drop(runtime);
        let _released = release_tx.send(());
        match done_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => {}
            Err(error) => {
                panic!("dropping the last runtime handle on the executor thread hung: {error}")
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !executor_finished.load(std::sync::atomic::Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "the detached executor thread never finished teardown"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn dropping_a_runtime_with_a_mounted_app_releases_its_state_and_host_threads() {
        let generator = match ScriptedGenerator::with_text("scripted/model", "hi") {
            Ok(generator) => generator,
            Err(error) => panic!("{error}"),
        };
        let runtime = Runtime::new(Provider::new(Arc::new(generator)));
        let state_weak = Arc::downgrade(&runtime.handle.inner.state);
        let executor_finished = runtime.handle.inner.state.host.finished();
        let session = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(session) => session,
            Err(error) => panic!("the test runtime could not start: {error}"),
        };
        let app = LuaPackage::new("lua.dropped-runtime", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                r#"freya.app.command("run", function() return { ready = true } end)"#,
                "@lua.dropped-runtime/init.lua",
            ),
        );
        let instance = match session.block_on(runtime.start_app(app, Vec::new())) {
            Ok(instance) => instance,
            Err(error) => panic!("the app did not start: {error}"),
        };
        let realm = match runtime.app_runtime(&instance) {
            Some(realm) => realm,
            None => panic!("the started app has no Lua realm"),
        };
        let realm_weak = Arc::downgrade(&realm);
        drop(realm);

        drop(runtime);
        drop(session);

        assert!(
            state_weak.upgrade().is_none(),
            "dropping the runtime must release the state even while an app is mounted"
        );
        assert!(
            realm_weak.upgrade().is_none(),
            "dropping the state must drop the app realm handle"
        );
        assert!(
            executor_finished.load(std::sync::atomic::Ordering::Acquire),
            "dropping the state must join the Tokio host executor thread"
        );
    }

    #[test]
    fn ui_snapshot_returns_owned_snapshots_and_reports_missing_or_stopped_instances() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.snapshot"),
            Vec::new(),
        );
        let initial = expect_ok(runtime.ui_snapshot(&instance_id), "initial snapshot");
        assert_eq!(initial.revision(), 1);
        assert_eq!(initial.views().len(), 1);
        assert_eq!(initial.instance_id(), &instance_id);
        assert_eq!(
            initial.views()[0].contribution_id(),
            &UiContributionId::new("chat.main")
        );
        assert_eq!(initial.views()[0].slot(), UiSlot::Main);
        assert_eq!(initial.views()[0].title(), Some("Chat"));

        assert_eq!(publish_ui_view(&instance, "chat.main"), 2);
        let first = expect_ok(runtime.ui_snapshot(&instance_id), "first snapshot");
        assert_eq!(first.revision(), 2);
        assert_eq!(first.views().len(), 1);
        assert_eq!(
            first.views()[0].contribution_id(),
            &UiContributionId::new("chat.main")
        );

        assert_eq!(publish_ui_view(&instance, "chat.status"), 3);
        let second = expect_ok(runtime.ui_snapshot(&instance_id), "second snapshot");
        assert_eq!(second.revision(), 3);
        assert_eq!(second.views().len(), 2);
        assert_eq!(
            first.revision(),
            2,
            "a returned snapshot must not change after later commits"
        );
        assert_eq!(first.views().len(), 1);

        let unknown =
            AppInstanceId::from_name(KernelName::from_string("freya.instance.missing".to_owned()));
        let missing = expect_err(runtime.ui_snapshot(&unknown), "unknown instance");
        assert_eq!(missing.code(), RuntimeErrorCode::InstanceNotFound);

        instance.stopped.store(true, Ordering::Release);
        let stopped = expect_err(runtime.ui_snapshot(&instance_id), "stopped instance");
        assert_eq!(stopped.code(), RuntimeErrorCode::InstanceStopped);

        let report = expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
        assert!(report.scope_closed());
        let removed = expect_err(runtime.ui_snapshot(&instance_id), "removed instance");
        assert_eq!(removed.code(), RuntimeErrorCode::InstanceNotFound);
    }

    #[test]
    fn a_snapshot_wait_returns_immediately_when_the_revision_differs() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            simple_app("lua.ui.wait.immediate"),
            Vec::new(),
        );
        assert_eq!(publish_ui_view(&instance, "chat.main"), 1);

        let counter = CountingWaker::new();
        let waker = counter.waker();
        let mut context = Context::from_waker(&waker);
        let mut waiter = Box::pin(runtime.wait_ui_snapshot(&instance_id, 0));
        let snapshot = match waiter.as_mut().poll(&mut context) {
            Poll::Ready(Ok(snapshot)) => snapshot,
            Poll::Ready(Err(error)) => panic!("waiting for revision 0 failed: {error}"),
            Poll::Pending => panic!("a differing revision must not wait"),
        };
        assert_eq!(snapshot.revision(), 1);
        assert_eq!(snapshot.views().len(), 1);
        assert_eq!(
            counter.count(),
            0,
            "returning an already differing snapshot must not register a wakeup"
        );

        let mut ahead = Box::pin(runtime.wait_ui_snapshot(&instance_id, 9));
        let ahead_snapshot = match ahead.as_mut().poll(&mut context) {
            Poll::Ready(Ok(snapshot)) => snapshot,
            Poll::Ready(Err(error)) => panic!("waiting for revision 9 failed: {error}"),
            Poll::Pending => panic!("the revision check is `!=`, so revision 1 differs from 9"),
        };
        assert_eq!(ahead_snapshot.revision(), 1);

        let park_counter = CountingWaker::new();
        let park_waker = park_counter.waker();
        let mut park_context = Context::from_waker(&park_waker);
        let mut parked = Box::pin(runtime.wait_ui_snapshot(&instance_id, 1));
        assert!(matches!(
            parked.as_mut().poll(&mut park_context),
            Poll::Pending
        ));
        assert_eq!(park_counter.count(), 0);
        drop(parked);
        drop(waiter);
        drop(ahead);
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn every_snapshot_waiter_wakes_when_a_commit_changes_the_revision() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            simple_app("lua.ui.wait.many"),
            Vec::new(),
        );

        let mut waiters = Vec::new();
        for _ in 0..3 {
            let counter = CountingWaker::new();
            let mut waiter = Box::pin(runtime.wait_ui_snapshot(&instance_id, 0));
            {
                let waker = counter.waker();
                let mut context = Context::from_waker(&waker);
                assert!(
                    matches!(waiter.as_mut().poll(&mut context), Poll::Pending),
                    "waiting for the current revision must park"
                );
            }
            assert_eq!(counter.count(), 0);
            waiters.push((waiter, counter));
        }

        let _changed = ui_mark_dirty(&instance, "chat.main");
        for (_, counter) in &waiters {
            assert_eq!(
                counter.count(),
                0,
                "a dirty mark does not advance the revision or wake waiters"
            );
        }

        assert_eq!(publish_ui_view(&instance, "chat.main"), 1);
        for (_, counter) in &waiters {
            assert!(
                counter.count() > 0,
                "a committed revision must wake every parked waiter"
            );
        }
        for (mut waiter, counter) in waiters {
            let waker = counter.waker();
            let mut context = Context::from_waker(&waker);
            let snapshot = match waiter.as_mut().poll(&mut context) {
                Poll::Ready(Ok(snapshot)) => snapshot,
                Poll::Ready(Err(error)) => panic!("the woken waiter failed: {error}"),
                Poll::Pending => panic!("the woken waiter stayed parked"),
            };
            assert_eq!(snapshot.revision(), 1);
            assert_eq!(snapshot.views().len(), 1);
        }
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn dropping_a_snapshot_waiter_is_cancellation_safe() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            simple_app("lua.ui.wait.drop"),
            Vec::new(),
        );
        let counter = CountingWaker::new();
        let waker = counter.waker();
        let mut waiter = Box::pin(runtime.wait_ui_snapshot(&instance_id, 0));
        let mut context = Context::from_waker(&waker);
        assert!(matches!(waiter.as_mut().poll(&mut context), Poll::Pending));
        drop(waiter);
        assert_eq!(ui_revision(&instance), 0);

        assert_eq!(publish_ui_view(&instance, "chat.main"), 1);
        assert_eq!(
            counter.count(),
            0,
            "a dropped waiter must not keep a waker registered for later commits"
        );
        assert_eq!(ui_revision(&instance), 1);

        let later_counter = CountingWaker::new();
        let later_waker = later_counter.waker();
        let mut later_context = Context::from_waker(&later_waker);
        let mut later = Box::pin(runtime.wait_ui_snapshot(&instance_id, 1));
        assert!(matches!(
            later.as_mut().poll(&mut later_context),
            Poll::Pending
        ));
        assert_eq!(publish_ui_view(&instance, "chat.status"), 2);
        assert!(later_counter.count() > 0);
        match later.as_mut().poll(&mut later_context) {
            Poll::Ready(Ok(snapshot)) => assert_eq!(snapshot.revision(), 2),
            Poll::Ready(Err(error)) => panic!("the later waiter failed: {error}"),
            Poll::Pending => panic!("the later waiter stayed parked"),
        }
        drop(later);
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn stopping_an_instance_wakes_snapshot_waiters_with_instance_stopped() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, _instance) = start_ui_app(
            &runtime,
            &session,
            simple_app("lua.ui.wait.stop"),
            Vec::new(),
        );
        let counter = CountingWaker::new();
        let waker = counter.waker();
        let mut waiter = Box::pin(runtime.wait_ui_snapshot(&instance_id, 0));
        let mut context = Context::from_waker(&waker);
        assert!(matches!(waiter.as_mut().poll(&mut context), Poll::Pending));

        let report = expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
        assert!(report.scope_closed());
        assert!(
            counter.count() > 0,
            "stopping an empty instance must still wake parked waiters"
        );
        let error = match waiter.as_mut().poll(&mut context) {
            Poll::Ready(Err(error)) => error,
            Poll::Ready(Ok(snapshot)) => panic!(
                "a stopped instance must not deliver snapshot revision {}",
                snapshot.revision()
            ),
            Poll::Pending => panic!("the stopped waiter stayed parked"),
        };
        assert_eq!(error.code(), RuntimeErrorCode::InstanceStopped);
        drop(waiter);

        let after_stop = expect_err(
            session.block_on(runtime.wait_ui_snapshot(&instance_id, 0)),
            "waiting after stop",
        );
        assert_eq!(after_stop.code(), RuntimeErrorCode::InstanceNotFound);

        let unknown = AppInstanceId::from_name(KernelName::from_string(
            "freya.instance.wait-missing".to_owned(),
        ));
        let missing = expect_err(
            session.block_on(runtime.wait_ui_snapshot(&unknown, 0)),
            "waiting on an unknown instance",
        );
        assert_eq!(missing.code(), RuntimeErrorCode::InstanceNotFound);
    }

    #[test]
    fn dispatching_an_authorized_action_invokes_lua_and_renders_a_new_snapshot() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.dispatch"),
            Vec::new(),
        );
        let initial = expect_ok(runtime.ui_snapshot(&instance_id), "initial snapshot");
        assert_eq!(initial.revision(), 1);
        assert_eq!(initial.views().len(), 1);
        let token = first_action_token(initial.views()[0].tree());

        expect_ok(
            dispatch_action(&runtime, &session, token, "hello"),
            "dispatching the authorized action",
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            1
        );
        let rendered = expect_ok(runtime.ui_snapshot(&instance_id), "rendered snapshot");
        assert_eq!(rendered.revision(), 2);
        assert_eq!(rendered.views().len(), 1);
        let tree = rendered.views()[0].tree();
        assert!(format!("{tree:?}").contains("count 1"));
        let new_token = first_action_token(tree);
        assert_ne!(new_token, token);
        let stale = expect_err(
            dispatch_action(&runtime, &session, token, "again"),
            "stale token after the action re-render",
        );
        assert_eq!(stale.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            1
        );
        assert!(!ui_is_dirty(&instance, "chat.main"));
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn dispatching_an_action_from_a_private_plugin_uses_its_retained_factory() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            simple_app("lua.ui.private-host"),
            vec![ui_panel_plugin()],
        );
        let plugin_id = PluginId::new("lua.ui.panel");
        let factory = match instance.package_factory(&plugin_id) {
            Some(factory) => factory,
            None => panic!("the private plugin factory was not retained"),
        };
        let _generation = package_runtime(&factory).generation();
        let initial = expect_ok(runtime.ui_snapshot(&instance_id), "initial snapshot");
        assert_eq!(initial.revision(), 1);
        let token = first_action_token(initial.views()[0].tree());
        expect_ok(
            dispatch_action(&runtime, &session, token, "ignored"),
            "dispatching the private plugin action",
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.panel.counter"),
            1
        );
        let rendered = expect_ok(runtime.ui_snapshot(&instance_id), "rendered snapshot");
        assert_eq!(rendered.revision(), 2);
        assert!(format!("{:?}", rendered.views()[0].tree()).contains("panel 1"));
        assert!(!ui_is_dirty(&instance, "panel.main"));

        let report = expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
        assert!(report.scope_closed());
        assert!(
            lock(&instance.packages).is_empty(),
            "stopping the instance must drop its retained package factories"
        );
    }

    #[test]
    fn forged_and_revoked_action_tokens_are_rejected_before_lua_runs() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.reject.forged"),
            Vec::new(),
        );
        let revision = publish_ui_view(&instance, "chat.main");

        let forged = UiActionToken::for_test(u64::MAX);
        let error = expect_err(
            dispatch_action(&runtime, &session, forged, "hi"),
            "forged action token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );

        let plugin_id = app_plugin_id(&instance);
        let generation = package_runtime(&instance.app_factory()).generation();
        let token = issue_ui_action_token(
            &instance,
            plugin_id,
            generation,
            "chat.main",
            "send",
            revision,
        );
        let revoked = revoke_token_for_test(&instance, |actions| {
            actions.revoke_contribution(&UiContributionId::new("chat.main"))
        });
        assert_eq!(revoked, 1);
        let error = expect_err(
            dispatch_action(&runtime, &session, token, "hi"),
            "revoked action token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );
        assert!(!ui_is_dirty(&instance, "chat.main"));
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn stale_revision_action_tokens_are_rejected_before_lua_runs() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.reject.stale"),
            Vec::new(),
        );
        let revision = publish_ui_view(&instance, "chat.main");
        let plugin_id = app_plugin_id(&instance);
        let generation = package_runtime(&instance.app_factory()).generation();
        let stale = issue_ui_action_token(
            &instance,
            plugin_id.clone(),
            generation,
            "chat.main",
            "send",
            revision,
        );
        let next_revision = publish_ui_view(&instance, "chat.main");
        assert_eq!(next_revision, revision + 1);
        let error = expect_err(
            dispatch_action(&runtime, &session, stale, "hi"),
            "stale revision token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );
        assert!(!ui_is_dirty(&instance, "chat.main"));

        let current = issue_ui_action_token(
            &instance,
            plugin_id,
            generation,
            "chat.main",
            "send",
            next_revision,
        );
        expect_ok(
            dispatch_action(&runtime, &session, current, "hi"),
            "dispatching a token for the current revision",
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            1
        );
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn cross_instance_and_wrong_scope_action_tokens_are_rejected_before_lua_runs() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (first_id, first) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.cross.first"),
            Vec::new(),
        );
        let (second_id, second) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.cross.second"),
            Vec::new(),
        );
        let revision = publish_ui_view(&first, "chat.main");
        let plugin_id = app_plugin_id(&first);
        let generation = package_runtime(&first.app_factory()).generation();

        let cross_instance = {
            let binding = UiActionBinding::new(
                second_id.clone(),
                first.scope.id(),
                plugin_id.clone(),
                generation,
                UiContributionId::new("chat.main"),
                "send",
                revision,
            );
            issue_binding_token(&first, binding)
        };
        let error = expect_err(
            dispatch_action(&runtime, &session, cross_instance, "hi"),
            "cross-instance action token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &first_id, "lua.ui.counter"),
            0
        );

        let wrong_scope = {
            let binding = UiActionBinding::new(
                first_id.clone(),
                second.scope.id(),
                plugin_id.clone(),
                generation,
                UiContributionId::new("chat.main"),
                "send",
                revision,
            );
            issue_binding_token(&first, binding)
        };
        let error = expect_err(
            dispatch_action(&runtime, &session, wrong_scope, "hi"),
            "wrong-scope action token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &first_id, "lua.ui.counter"),
            0
        );

        let valid =
            issue_ui_action_token(&first, plugin_id, generation, "chat.main", "send", revision);
        expect_ok(
            dispatch_action(&runtime, &session, valid, "hi"),
            "dispatching a valid token after rejections",
        );
        assert_eq!(
            ui_counter(&runtime, &session, &first_id, "lua.ui.counter"),
            1
        );
        assert_eq!(
            ui_counter(&runtime, &session, &second_id, "lua.ui.counter"),
            0
        );
        expect_ok(
            session.block_on(runtime.stop_app(&first_id)),
            "stop first app",
        );
        expect_ok(
            session.block_on(runtime.stop_app(&second_id)),
            "stop second app",
        );
    }

    #[test]
    fn stopping_an_instance_rejects_its_action_tokens() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.reject.stopped"),
            Vec::new(),
        );
        let revision = publish_ui_view(&instance, "chat.main");
        let plugin_id = app_plugin_id(&instance);
        let generation = package_runtime(&instance.app_factory()).generation();
        let token = issue_ui_action_token(
            &instance,
            plugin_id,
            generation,
            "chat.main",
            "send",
            revision,
        );
        let report = expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
        assert!(report.scope_closed());

        let error = expect_err(
            dispatch_action(&runtime, &session, token, "hi"),
            "stopped-instance action token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
    }

    #[test]
    fn inactive_plugin_and_missing_action_tokens_are_rejected_before_lua_runs() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.reject.inactive"),
            Vec::new(),
        );
        let revision = publish_ui_view(&instance, "chat.main");
        let plugin_id = app_plugin_id(&instance);
        let generation = package_runtime(&instance.app_factory()).generation();

        let wrong_generation = issue_ui_action_token(
            &instance,
            plugin_id.clone(),
            Generation::allocate(),
            "chat.main",
            "send",
            revision,
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, wrong_generation, "hi"),
            "wrong generation token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );

        let missing_plugin = issue_ui_action_token(
            &instance,
            PluginId::new("lua.ui.missing"),
            generation,
            "chat.main",
            "send",
            revision,
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, missing_plugin, "hi"),
            "missing plugin token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );

        let missing_action = issue_ui_action_token(
            &instance,
            plugin_id.clone(),
            generation,
            "chat.main",
            "missing",
            revision,
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, missing_action, "hi"),
            "missing action token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );
        assert!(!ui_is_dirty(&instance, "chat.main"));

        let live = issue_ui_action_token(
            &instance,
            plugin_id.clone(),
            generation,
            "chat.main",
            "send",
            revision,
        );
        assert!(
            authorize_binding(&instance, live, revision).is_ok(),
            "the live token must authorize before its plugin deactivates"
        );
        let _unloaded = expect_ok(
            session.block_on(state.kernel.unload_in(instance.scope.id(), plugin_id)),
            "unloading the package plugin",
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, live, "hi"),
            "inactive plugin token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn a_lua_action_failure_maps_to_ui_action_failed_without_panicking() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.reject.explode"),
            Vec::new(),
        );
        let revision = publish_ui_view(&instance, "chat.main");
        let plugin_id = app_plugin_id(&instance);
        let generation = package_runtime(&instance.app_factory()).generation();
        let token = issue_ui_action_token(
            &instance,
            plugin_id,
            generation,
            "chat.main",
            "explode",
            revision,
        );

        let error = expect_err(
            dispatch_action(&runtime, &session, token, "hi"),
            "failing Lua action",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionFailed);
        assert_eq!(error.code().as_str(), "UI_ACTION_FAILED");
        assert!(
            error.message().contains("action exploded"),
            "the Lua error text was lost: {}",
            error.message()
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );
        assert!(!ui_is_dirty(&instance, "chat.main"));
        assert_eq!(ui_revision(&instance), revision);
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn dropping_one_snapshot_waiter_does_not_wake_it_or_disturb_other_waiters() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            simple_app("lua.ui.wait.drop-one"),
            Vec::new(),
        );

        let kept_counter = CountingWaker::new();
        let kept_waker = kept_counter.waker();
        let mut kept = Box::pin(runtime.wait_ui_snapshot(&instance_id, 0));
        let mut kept_context = Context::from_waker(&kept_waker);
        assert!(matches!(
            kept.as_mut().poll(&mut kept_context),
            Poll::Pending
        ));

        let dropped_counter = CountingWaker::new();
        let dropped_waker = dropped_counter.waker();
        let mut dropped = Box::pin(runtime.wait_ui_snapshot(&instance_id, 0));
        let mut dropped_context = Context::from_waker(&dropped_waker);
        assert!(matches!(
            dropped.as_mut().poll(&mut dropped_context),
            Poll::Pending
        ));
        drop(dropped);

        assert_eq!(publish_ui_view(&instance, "chat.main"), 1);
        assert_eq!(
            dropped_counter.count(),
            0,
            "a dropped waiter must not keep a waker registered for later commits"
        );
        assert!(
            kept_counter.count() > 0,
            "dropping one waiter must not disturb another parked waiter"
        );
        assert_eq!(ui_revision(&instance), 1);
        let snapshot = match kept.as_mut().poll(&mut kept_context) {
            Poll::Ready(Ok(snapshot)) => snapshot,
            Poll::Ready(Err(error)) => panic!("the kept waiter failed: {error}"),
            Poll::Pending => panic!("the kept waiter stayed parked after a commit"),
        };
        assert_eq!(snapshot.revision(), 1);
        assert_eq!(snapshot.views().len(), 1);
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn stopping_an_instance_with_committed_views_wakes_waiters_and_invalidates_old_tokens() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.lifecycle.stop"),
            Vec::new(),
        );
        let revision = publish_ui_view(&instance, "chat.main");
        assert!(
            revision > 1,
            "the initial Lua render committed before the manual view"
        );
        let plugin_id = app_plugin_id(&instance);
        let generation = package_runtime(&instance.app_factory()).generation();
        let old_token = issue_ui_action_token(
            &instance,
            plugin_id,
            generation,
            "chat.main",
            "send",
            revision,
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );

        let first_counter = CountingWaker::new();
        let first_waker = first_counter.waker();
        let mut first_waiter = Box::pin(runtime.wait_ui_snapshot(&instance_id, revision));
        let mut first_context = Context::from_waker(&first_waker);
        assert!(matches!(
            first_waiter.as_mut().poll(&mut first_context),
            Poll::Pending
        ));
        let second_counter = CountingWaker::new();
        let second_waker = second_counter.waker();
        let mut second_waiter = Box::pin(runtime.wait_ui_snapshot(&instance_id, revision));
        let mut second_context = Context::from_waker(&second_waker);
        assert!(matches!(
            second_waiter.as_mut().poll(&mut second_context),
            Poll::Pending
        ));

        let report = expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
        assert!(report.scope_closed());
        assert!(
            first_counter.count() > 0,
            "stopping must wake every parked snapshot waiter"
        );
        assert!(
            second_counter.count() > 0,
            "stopping must wake every parked snapshot waiter"
        );
        let first_error =
            expect_stopped_snapshot_waiter(&mut first_waiter, &first_waker, "first waiter");
        assert_eq!(first_error.code(), RuntimeErrorCode::InstanceStopped);
        let second_error =
            expect_stopped_snapshot_waiter(&mut second_waiter, &second_waker, "second waiter");
        assert_eq!(second_error.code(), RuntimeErrorCode::InstanceStopped);
        assert!(
            ui_snapshot(&instance).views().is_empty(),
            "stopping must clear committed UI views"
        );
        assert_eq!(
            ui_snapshot(&instance).revision(),
            revision + 1,
            "clearing committed views advances the revision"
        );
        assert_eq!(ui_revision(&instance), revision + 1);
        let removed = expect_err(
            runtime.ui_snapshot(&instance_id),
            "stopped instance snapshot",
        );
        assert_eq!(removed.code(), RuntimeErrorCode::InstanceNotFound);
        let waited = expect_err(
            session.block_on(runtime.wait_ui_snapshot(&instance_id, 0)),
            "waiting on a stopped instance",
        );
        assert_eq!(waited.code(), RuntimeErrorCode::InstanceNotFound);
        let rejected = expect_err(
            dispatch_action(&runtime, &session, old_token, "hi"),
            "stopped instance action token",
        );
        assert_eq!(rejected.code(), RuntimeErrorCode::UiActionRejected);

        let (replacement_id, replacement) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.lifecycle.replacement"),
            Vec::new(),
        );
        let replacement_revision = publish_ui_view(&replacement, "chat.main");
        let replacement_generation = package_runtime(&replacement.app_factory()).generation();
        let replacement_token = issue_ui_action_token(
            &replacement,
            app_plugin_id(&replacement),
            replacement_generation,
            "chat.main",
            "send",
            replacement_revision,
        );
        assert_ne!(
            replacement_token, old_token,
            "a new instance must never reuse a stopped instance's token"
        );
        let stale = expect_err(
            dispatch_action(&runtime, &session, old_token, "stale"),
            "old token after a new instance started",
        );
        assert_eq!(stale.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &replacement_id, "lua.ui.counter"),
            0
        );
        expect_ok(
            dispatch_action(&runtime, &session, replacement_token, "fresh"),
            "dispatched the replacement instance token",
        );
        assert_eq!(
            ui_counter(&runtime, &session, &replacement_id, "lua.ui.counter"),
            1
        );
        expect_ok(
            session.block_on(runtime.stop_app(&replacement_id)),
            "stop replacement",
        );
    }

    #[test]
    fn aborting_an_instance_wakes_its_snapshot_waiters_and_invalidates_its_ui_authority() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.lifecycle.abort"),
            Vec::new(),
        );
        let revision = publish_ui_view(&instance, "chat.main");
        let plugin_id = app_plugin_id(&instance);
        let generation = package_runtime(&instance.app_factory()).generation();
        let token = issue_ui_action_token(
            &instance,
            plugin_id,
            generation,
            "chat.main",
            "send",
            revision,
        );

        let counter = CountingWaker::new();
        let waker = counter.waker();
        let mut waiter = Box::pin(runtime.wait_ui_snapshot(&instance_id, revision));
        let mut context = Context::from_waker(&waker);
        assert!(matches!(waiter.as_mut().poll(&mut context), Poll::Pending));

        let handle = runtime.handle();
        session.block_on(handle.abort_start(&instance));
        assert!(
            counter.count() > 0,
            "aborting must wake parked snapshot waiters"
        );
        let error = expect_stopped_snapshot_waiter(&mut waiter, &waker, "aborted waiter");
        assert_eq!(error.code(), RuntimeErrorCode::InstanceStopped);
        assert!(ui_snapshot(&instance).views().is_empty());
        assert_eq!(ui_revision(&instance), revision + 1);
        match authorize_binding(&instance, token, revision) {
            Ok(_) => panic!("aborting an instance must revoke its issued UI action tokens"),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected),
        }
        let removed = expect_err(
            runtime.ui_snapshot(&instance_id),
            "aborted instance snapshot",
        );
        assert_eq!(removed.code(), RuntimeErrorCode::InstanceNotFound);
        let waited = expect_err(
            session.block_on(runtime.wait_ui_snapshot(&instance_id, 0)),
            "aborted instance wait",
        );
        assert_eq!(waited.code(), RuntimeErrorCode::InstanceNotFound);
        let rejected = expect_err(
            dispatch_action(&runtime, &session, token, "hi"),
            "aborted instance action",
        );
        assert_eq!(rejected.code(), RuntimeErrorCode::UiActionRejected);
    }

    #[test]
    fn dropping_the_start_future_wakes_snapshot_waiters_and_rejects_its_removed_instance() {
        let runtime = test_runtime();
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();
        let app = LuaPackage::new("lua.ui.dropped-waiter", "1.0.0")
            .require("missing.drop.service")
            .with_source(freya_lua_host::PackageSource::inline(
                r#"freya.app.command("run", function() return { ready = true } end)"#,
                "@lua.ui.dropped-waiter/init.lua",
            ));
        let handle = runtime.handle();
        let mut start = Box::pin(handle.start_app(app, Vec::new()));
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        assert!(
            matches!(start.as_mut().poll(&mut context), Poll::Pending),
            "the first poll must only start the mount"
        );
        let (instance_id, instance) = {
            let instances = lock(&state.instances);
            let instance = instances
                .values()
                .next()
                .unwrap_or_else(|| panic!("the mount did not register its instance"));
            (instance.id.clone(), Arc::clone(instance))
        };
        let revision = publish_ui_view(&instance, "chat.main");
        let token = issue_ui_action_token(
            &instance,
            app_plugin_id(&instance),
            Generation::allocate(),
            "chat.main",
            "send",
            revision,
        );

        let counter = CountingWaker::new();
        let waiter_waker = counter.waker();
        let mut waiter = Box::pin(runtime.wait_ui_snapshot(&instance_id, revision));
        {
            let mut waiter_context = Context::from_waker(&waiter_waker);
            assert!(matches!(
                waiter.as_mut().poll(&mut waiter_context),
                Poll::Pending
            ));
        }

        drop(start);

        assert!(
            lock(&state.instances).is_empty(),
            "a dropped start future must remove its instance"
        );
        assert!(
            counter.count() > 0,
            "dropping the start future must wake parked snapshot waiters"
        );
        let error =
            expect_stopped_snapshot_waiter(&mut waiter, &waiter_waker, "dropped-start waiter");
        assert_eq!(error.code(), RuntimeErrorCode::InstanceStopped);
        assert!(ui_snapshot(&instance).views().is_empty());
        assert_eq!(ui_revision(&instance), 2);
        match authorize_binding(&instance, token, revision) {
            Ok(_) => panic!("dropping a start future must revoke issued UI action tokens"),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected),
        }
        let removed = expect_err(runtime.ui_snapshot(&instance_id), "dropped-start snapshot");
        assert_eq!(removed.code(), RuntimeErrorCode::InstanceNotFound);
        let waited = expect_err(
            session.block_on(runtime.wait_ui_snapshot(&instance_id, 0)),
            "dropped-start wait",
        );
        assert_eq!(waited.code(), RuntimeErrorCode::InstanceNotFound);
        let rejected = expect_err(
            dispatch_action(&runtime, &session, token, "hi"),
            "dropped-start action",
        );
        assert_eq!(rejected.code(), RuntimeErrorCode::UiActionRejected);
    }

    #[test]
    fn revoking_action_tokens_through_every_binding_path_rejects_dispatch_before_lua_runs() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.revoke.dispatch"),
            Vec::new(),
        );
        let revision = publish_ui_view(&instance, "chat.main");
        let plugin_id = app_plugin_id(&instance);
        let generation = package_runtime(&instance.app_factory()).generation();

        let scope_token = issue_ui_action_token(
            &instance,
            plugin_id.clone(),
            generation,
            "chat.main",
            "send",
            revision,
        );
        assert_eq!(
            revoke_token_for_test(&instance, |actions| actions
                .revoke_scope(instance.scope.id())),
            1
        );
        assert_eq!(
            revoke_token_for_test(&instance, |actions| actions
                .revoke_scope(instance.scope.id())),
            0,
            "repeated scope revocation is idempotent"
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, scope_token, "scope"),
            "scope-revoked token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(error.code().as_str(), "UI_ACTION_REJECTED");
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );

        let instance_token = issue_ui_action_token(
            &instance,
            plugin_id.clone(),
            generation,
            "chat.main",
            "send",
            revision,
        );
        assert_eq!(
            revoke_token_for_test(&instance, |actions| actions.revoke_instance(&instance_id)),
            1
        );
        assert_eq!(
            revoke_token_for_test(&instance, |actions| actions.revoke_instance(&instance_id)),
            0,
            "repeated instance revocation is idempotent"
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, instance_token, "instance"),
            "instance-revoked token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );

        let activation_token = issue_ui_action_token(
            &instance,
            plugin_id.clone(),
            generation,
            "chat.main",
            "send",
            revision,
        );
        assert_eq!(
            revoke_token_for_test(&instance, |actions| {
                actions.revoke_activation(&plugin_id, generation)
            }),
            1
        );
        assert_eq!(
            revoke_token_for_test(&instance, |actions| {
                actions.revoke_activation(&plugin_id, generation)
            }),
            0,
            "repeated activation revocation is idempotent"
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, activation_token, "activation"),
            "activation-revoked token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );

        let cleared_token = issue_ui_action_token(
            &instance,
            plugin_id.clone(),
            generation,
            "chat.main",
            "send",
            revision,
        );
        assert_eq!(revoke_token_for_test(&instance, UiActionBindings::clear), 1);
        assert_eq!(
            revoke_token_for_test(&instance, UiActionBindings::clear),
            0,
            "repeated clearing is idempotent"
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, cleared_token, "clear"),
            "cleared token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );

        let fresh = issue_ui_action_token(
            &instance,
            plugin_id,
            generation,
            "chat.main",
            "send",
            revision,
        );
        let issued = [
            scope_token,
            instance_token,
            activation_token,
            cleared_token,
            fresh,
        ];
        assert!(
            issued.len() > 1,
            "the uniqueness check must inspect issued tokens"
        );
        for (index, token) in issued.iter().enumerate() {
            for earlier in &issued[..index] {
                assert_ne!(
                    token, earlier,
                    "revoking a token must never let its identity be reissued"
                );
            }
        }
        for revoked in [scope_token, instance_token, activation_token, cleared_token] {
            let error = expect_err(
                dispatch_action(&runtime, &session, revoked, "revoked"),
                "revoked token after a new token was issued",
            );
            assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        }
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );
        expect_ok(
            dispatch_action(&runtime, &session, fresh, "fresh"),
            "dispatched the fresh token",
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            1
        );
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    #[test]
    fn tokens_bound_to_missing_views_other_plugins_or_unknown_tables_are_rejected_before_lua_runs()
    {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.wrong.binding"),
            vec![ui_panel_plugin()],
        );
        let revision = publish_ui_view(&instance, "chat.main");
        let app_plugin = app_plugin_id(&instance);
        let app_generation = package_runtime(&instance.app_factory()).generation();
        let panel_id = PluginId::new("lua.ui.panel");
        let panel_factory = match instance.package_factory(&panel_id) {
            Some(factory) => factory,
            None => panic!("the private plugin factory was not retained"),
        };
        let panel_generation = package_runtime(&panel_factory).generation();

        let missing_view = issue_ui_action_token(
            &instance,
            app_plugin.clone(),
            app_generation,
            "chat.missing",
            "send",
            revision,
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, missing_view, "hi"),
            "missing view token",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
        assert_eq!(error.code().as_str(), "UI_ACTION_REJECTED");

        let foreign_view = issue_ui_action_token(
            &instance,
            panel_id.clone(),
            panel_generation,
            "chat.main",
            "send",
            revision,
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, foreign_view, "hi"),
            "binding to another plugin's view",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);

        let foreign_action = issue_ui_action_token(
            &instance,
            app_plugin.clone(),
            app_generation,
            "panel.main",
            "toggle",
            revision,
        );
        let error = expect_err(
            dispatch_action(&runtime, &session, foreign_action, "hi"),
            "app plugin bound to the panel view",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);

        let unknown = {
            let mut foreign_table = UiActionBindings::new();
            foreign_table.issue(UiActionBinding::new(
                instance_id.clone(),
                instance.scope.id(),
                app_plugin.clone(),
                app_generation,
                UiContributionId::from("chat.main"),
                "send",
                revision,
            ))
        };
        let error = expect_err(
            dispatch_action(&runtime, &session, unknown, "hi"),
            "token unknown to the runtime",
        );
        assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);

        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.panel.counter"),
            0
        );
        assert!(!ui_is_dirty(&instance, "chat.main"));

        let valid_panel = issue_ui_action_token(
            &instance,
            panel_id,
            panel_generation,
            "panel.main",
            "toggle",
            revision,
        );
        expect_ok(
            dispatch_action(&runtime, &session, valid_panel, "hi"),
            "valid panel action",
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.panel.counter"),
            1
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            0
        );
        expect_ok(session.block_on(runtime.stop_app(&instance_id)), "stop_app");
    }

    const DIAGNOSTIC_UI_SOURCE: &str = r#"
local mode = "good"
freya.ui.view("diag.main", { slot = "main", title = "Diag" }, function()
    if mode == "error" then
        error("view exploded")
    end
    if mode == "invalid" then
        return { type = "canvas", key = "root" }
    end
    if mode == "unknown_field" then
        return { type = "text", key = "root", text = "x", bogus = "x" }
    end
    if mode == "unknown_style_key" then
        return { type = "text", key = "root", text = "x", style = { ghost = "small" } }
    end
    if mode == "unknown_style_token" then
        return { type = "text", key = "root", text = "x", style = { gap = "huge" } }
    end
    if mode == "oversize" then
        return { type = "text", key = "root", text = string.rep("a", 70000) }
    end
    if mode == "cycle" then
        local value = {}
        value.self = value
        return value
    end
    if mode == "function" then
        return function() end
    end
    if mode == "undeclared" then
        return {
            type = "column",
            key = "root",
            children = {
                { type = "text", key = "label", text = "unreachable" },
                { type = "button", key = "ghost", label = "Ghost", action = "not_registered" }
            }
        }
    end
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "mode", text = "mode " .. mode },
            { type = "button", key = "switch", label = "Switch", action = "switch" }
        }
    }
end)
freya.ui.action("diag.main", "switch", function(arguments)
    mode = arguments.mode
    return { mode = mode }
end)
"#;

    const SELF_INVALIDATING_VIEW_SOURCE: &str = r#"
local calls = 0
local interjected = false
freya.context.register_service("lua.ui.render.calls", function()
    return { calls = calls }
end)
freya.ui.view("self.main", { slot = "main" }, function(context)
    calls = calls + 1
    if not interjected then
        interjected = true
        freya.ui.invalidate("self.main")
    end
    return {
        type = "text",
        key = "root",
        text = "render " .. calls .. " " .. context.view .. " " .. context.slot
    }
end)
"#;

    const GATED_VIEW_SOURCE: &str = r#"
freya.ui.view("gated.main", { slot = "main" }, function()
    local reply = freya.llm.generate({ prompt = "hold", model = "scripted/model" })
    return { type = "text", key = "root", text = reply.text }
end)
"#;

    fn dispatch_with_values(
        runtime: &Runtime,
        session: &tokio::runtime::Runtime,
        token: UiActionToken,
        key: &str,
        value: &str,
    ) -> Result<(), RuntimeError> {
        let request = UiActionRequest::new(
            token,
            HostValue::map([(key.to_owned(), HostValue::String(value.to_owned()))]),
        );
        session.block_on(runtime.dispatch_ui_action(request))
    }

    #[test]
    fn invalid_trees_and_view_errors_keep_the_last_tree_and_record_diagnostics() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let app = LuaPackage::new("lua.ui.diag", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(DIAGNOSTIC_UI_SOURCE, "@lua.ui.diag/init.lua"),
        );
        let instance_id = expect_ok(
            session.block_on(runtime.start_app(app, Vec::new())),
            "starting the diagnostic app",
        );
        let instance = registered_instance(&state, &instance_id);
        let contribution = UiContributionId::new("diag.main");
        let initial = ui_snapshot(&instance);
        assert_eq!(initial.revision(), 1);
        assert_eq!(initial.views().len(), 1);
        let token = first_action_token(initial.views()[0].tree());

        expect_ok(
            dispatch_with_values(&runtime, &session, token, "mode", "invalid"),
            "dispatching the invalid-tree action",
        );
        assert_eq!(ui_snapshot(&instance), initial);
        assert_eq!(ui_revision(&instance), 1);
        let failure = match instance.ui.scheduler().render_failure(&contribution) {
            Some(failure) => failure,
            None => panic!("an invalid view tree must record a render failure diagnostic"),
        };
        assert_eq!(failure.error().code(), RuntimeErrorCode::UiTreeInvalid);
        assert!(format!("{:?}", initial.views()[0].tree()).contains("mode good"));

        expect_ok(
            dispatch_with_values(&runtime, &session, token, "mode", "error"),
            "dispatching the failing-view action",
        );
        assert_eq!(ui_snapshot(&instance), initial);
        let failure = match instance.ui.scheduler().render_failure(&contribution) {
            Some(failure) => failure,
            None => panic!("a Lua view error must record a render failure diagnostic"),
        };
        assert_eq!(failure.error().code(), RuntimeErrorCode::LuaFailed);
        assert!(
            failure.error().message().contains("view exploded"),
            "the Lua error text was lost: {}",
            failure.error().message()
        );

        expect_ok(
            dispatch_with_values(&runtime, &session, token, "mode", "good"),
            "dispatching the recovery action",
        );
        let recovered = ui_snapshot(&instance);
        assert_eq!(recovered.revision(), 2);
        assert!(instance
            .ui
            .scheduler()
            .render_failure(&contribution)
            .is_none());
        expect_ok(
            session.block_on(runtime.stop_app(&instance_id)),
            "stopping the test app",
        );
    }

    #[test]
    fn invalid_tree_categories_and_callback_failures_record_diagnostics() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let app = LuaPackage::new("lua.ui.diag.categories", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                DIAGNOSTIC_UI_SOURCE,
                "@lua.ui.diag.categories/init.lua",
            ),
        );
        let instance_id = expect_ok(
            session.block_on(runtime.start_app(app, Vec::new())),
            "starting the diagnostic category app",
        );
        let instance = registered_instance(&state, &instance_id);
        let contribution = UiContributionId::new("diag.main");
        let initial = ui_snapshot(&instance);
        assert_eq!(initial.revision(), 1);
        let token = first_action_token(initial.views()[0].tree());
        let cases = [
            ("error", RuntimeErrorCode::LuaFailed, "view exploded"),
            ("invalid", RuntimeErrorCode::UiTreeInvalid, "canvas"),
            ("unknown_field", RuntimeErrorCode::UiTreeInvalid, "bogus"),
            (
                "unknown_style_key",
                RuntimeErrorCode::UiTreeInvalid,
                "ghost",
            ),
            (
                "unknown_style_token",
                RuntimeErrorCode::UiTreeInvalid,
                "huge",
            ),
            ("oversize", RuntimeErrorCode::UiTreeInvalid, "exceeded"),
            ("cycle", RuntimeErrorCode::LuaFailed, "cycle"),
            ("function", RuntimeErrorCode::LuaFailed, "function"),
            (
                "undeclared",
                RuntimeErrorCode::UiTreeInvalid,
                "undeclared action",
            ),
        ];
        for (mode, expected_code, fragment) in cases {
            expect_ok(
                dispatch_with_values(&runtime, &session, token, "mode", mode),
                "dispatching the invalid-view action",
            );
            let failure = match instance.ui.scheduler().render_failure(&contribution) {
                Some(failure) => failure,
                None => panic!("mode `{mode}` did not record a render failure diagnostic"),
            };
            assert_eq!(
                failure.error().code(),
                expected_code,
                "mode `{mode}` diagnostic code"
            );
            assert!(
                failure.error().message().contains(fragment),
                "mode `{mode}` diagnostic lost `{fragment}`: {}",
                failure.error().message()
            );
            assert_eq!(
                ui_snapshot(&instance),
                initial,
                "mode `{mode}` must not publish or replace the last tree"
            );
        }
        expect_ok(
            dispatch_with_values(&runtime, &session, token, "mode", "good"),
            "dispatching the recovery action",
        );
        assert_eq!(ui_snapshot(&instance).revision(), 2);
        assert!(instance
            .ui
            .scheduler()
            .render_failure(&contribution)
            .is_none());
        expect_ok(
            session.block_on(runtime.stop_app(&instance_id)),
            "stopping the diagnostic category app",
        );
    }

    #[test]
    fn a_view_callback_invalidation_runs_on_the_realm_thread_without_deadlocking() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let app = LuaPackage::new("lua.ui.self-invalidate", "1.0.0")
            .provide("lua.ui.render.calls")
            .with_source(freya_lua_host::PackageSource::inline(
                SELF_INVALIDATING_VIEW_SOURCE,
                "@lua.ui.self-invalidate/init.lua",
            ));
        let instance_id = expect_ok(
            session.block_on(runtime.start_app(app, Vec::new())),
            "starting the diagnostic app",
        );
        let instance = registered_instance(&state, &instance_id);
        let snapshot = ui_snapshot(&instance);
        assert_eq!(snapshot.revision(), 1);
        assert_eq!(snapshot.views().len(), 1);
        assert_eq!(
            view_text_for_test(snapshot.views()[0].tree()),
            "render 2 self.main main"
        );
        let calls = expect_ok(
            session.block_on(runtime.call_service(
                &instance_id,
                "lua.ui.render.calls",
                HostValue::Null,
            )),
            "reading the render call counter",
        );
        assert_eq!(calls.get("calls").and_then(HostValue::as_i64), Some(2));
        expect_ok(
            session.block_on(runtime.stop_app(&instance_id)),
            "stopping the test app",
        );
    }

    #[test]
    fn dropping_a_start_future_with_a_gated_render_discards_the_late_result() {
        let gate = ScriptedGate::new();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let base = match ScriptedGenerator::with_text("scripted/model", "late") {
            Ok(generator) => generator,
            Err(error) => panic!("{error}"),
        };
        let generator = base.with_gate(gate.clone()).with_entry_signal(entered_tx);
        let runtime = Runtime::new(Provider::new(Arc::new(generator)));
        let state = Arc::clone(&runtime.handle.inner.state);
        let session = current_thread_session();
        let app = LuaPackage::new("lua.ui.gated-dropped", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                GATED_VIEW_SOURCE,
                "@lua.ui.gated-dropped/init.lua",
            ),
        );
        let handle = runtime.handle();
        let (notify_tx, notify_rx) = tokio::sync::oneshot::channel();
        let signal_thread = std::thread::spawn(move || {
            let entered = entered_rx.recv_timeout(Duration::from_secs(10)).is_ok();
            let _sent = notify_tx.send(entered);
        });
        let instance = session.block_on(async {
            let mut start = Box::pin(handle.start_app(app, Vec::new()));
            let entered = tokio::select! {
                _ = &mut start => panic!("the gated start unexpectedly completed"),
                entered = notify_rx => entered,
            };
            match entered {
                Ok(true) => {}
                _ => panic!("the gated view callback never reached the model call"),
            }
            let instance = {
                let instances = lock(&state.instances);
                instances
                    .values()
                    .next()
                    .cloned()
                    .unwrap_or_else(|| panic!("the gated mount did not register an instance"))
            };
            drop(start);
            instance
        });
        let _joined = signal_thread.join();
        assert!(lock(&state.instances).is_empty());
        assert!(ui_snapshot(&instance).views().is_empty());
        assert_eq!(ui_revision(&instance), 0);
        let job = instance.ui.scheduler().next_job();
        assert!(
            job.is_none(),
            "clearing the instance must remove the scheduled view before the late result"
        );
        let mut settled = instance.ui.subscribe_render_settled_for_test();
        gate.open();
        expect_ok(
            session.block_on(async {
                loop {
                    if *settled.borrow() >= 2 {
                        return Ok(());
                    }
                    if settled.changed().await.is_err() {
                        return Err(RuntimeError::new(
                            RuntimeErrorCode::InstanceStopped,
                            "the render task stopped before settling",
                        ));
                    }
                }
            }),
            "waiting for the late render to settle",
        );
        assert!(
            ui_snapshot(&instance).views().is_empty(),
            "the late gated render must not publish after the start was dropped"
        );
        assert_eq!(ui_revision(&instance), 0);
        assert!(instance.ui.scheduler().is_idle());
    }

    #[test]
    fn coordinator_rejects_unknown_slots_and_duplicate_claims_atomically() {
        let state = RuntimeState::new(
            Provider::new(Arc::new(
                match ScriptedGenerator::with_text("scripted/model", "hi") {
                    Ok(generator) => generator,
                    Err(error) => panic!("{error}"),
                },
            )),
            ValueLimits::default(),
            Runtime::DEFAULT_RUN_INPUT_CAPACITY,
            Runtime::DEFAULT_INTERACTION_CAPACITY,
            JobLimits::default(),
            Arc::new(EventLogService::in_memory()),
            CapabilityBackends::new(),
        );
        let instance_id = state.allocate_instance();
        let scope = expect_ok(
            state.kernel.scope().create_child(ScopeVisibility::Inherit),
            "create child scope for the coordinator test",
        );
        let coordinator = UiCoordinator::new(instance_id);
        let plugin = PluginId::new("lua.ui.claims");
        let generation = Generation::allocate();
        let unknown = vec![LuaViewRegistration {
            id: "bad.view".to_owned(),
            slot: "toast".to_owned(),
            title: None,
            callback: 1,
        }];
        let error = expect_err(
            coordinator.claim_activation(ClaimActivation {
                plugin_id: &plugin,
                generation,
                scope_id: scope.id(),
                activation: None,
                role: LuaPackageRole::App,
                views: &unknown,
                actions: &[],
            }),
            "unknown slot claim",
        );
        assert_eq!(error.code(), freya_kernel::KernelErrorCode::AdapterFailed);
        assert!(error.to_string().contains("UI_VIEW_INVALID"));

        let private_main = vec![LuaViewRegistration {
            id: "private.main".to_owned(),
            slot: "main".to_owned(),
            title: None,
            callback: 2,
        }];
        let error = expect_err(
            coordinator.claim_activation(ClaimActivation {
                plugin_id: &plugin,
                generation,
                scope_id: scope.id(),
                activation: None,
                role: LuaPackageRole::PrivatePlugin,
                views: &private_main,
                actions: &[],
            }),
            "private main slot claim",
        );
        assert!(error.to_string().contains("UI_SLOT_UNAUTHORIZED"));

        let duplicate_batch = vec![
            LuaViewRegistration {
                id: "dup.view".to_owned(),
                slot: "panel".to_owned(),
                title: None,
                callback: 3,
            },
            LuaViewRegistration {
                id: "dup.view".to_owned(),
                slot: "sidebar".to_owned(),
                title: None,
                callback: 4,
            },
        ];
        let error = expect_err(
            coordinator.claim_activation(ClaimActivation {
                plugin_id: &plugin,
                generation,
                scope_id: scope.id(),
                activation: None,
                role: LuaPackageRole::App,
                views: &duplicate_batch,
                actions: &[],
            }),
            "duplicate contribution batch",
        );
        assert!(error.to_string().contains("UI_CONTRIBUTION_DUPLICATE"));
        assert!(
            coordinator
                .claim_activation(ClaimActivation {
                    plugin_id: &plugin,
                    generation,
                    scope_id: scope.id(),
                    activation: None,
                    role: LuaPackageRole::App,
                    views: &[LuaViewRegistration {
                        id: "clean.view".to_owned(),
                        slot: "panel".to_owned(),
                        title: None,
                        callback: 5,
                    }],
                    actions: &[],
                })
                .is_ok(),
            "a rejected claim must not leave a partial claim behind"
        );
    }

    #[test]
    fn unloading_a_plugin_revokes_its_view_tokens_and_refreshes_peer_tokens() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.unload.host"),
            vec![ui_panel_plugin()],
        );
        let initial = ui_snapshot(&instance);
        assert_eq!(initial.revision(), 2);
        assert_eq!(initial.views().len(), 2);
        let app_token = first_action_token(initial.views()[0].tree());
        let plugin_token = first_action_token(initial.views()[1].tree());
        assert_eq!(initial.views()[0].contribution_id().as_str(), "chat.main");
        assert_eq!(initial.views()[1].contribution_id().as_str(), "panel.main");

        let plugin_id = PluginId::new("lua.ui.panel");
        expect_ok(
            session.block_on(state.kernel.unload_in(instance.scope.id(), plugin_id)),
            "unloading the private plugin",
        );
        let after_unload = ui_snapshot(&instance);
        assert_eq!(after_unload.revision(), 3);
        assert_eq!(after_unload.views().len(), 1);
        assert_eq!(
            after_unload.views()[0].contribution_id().as_str(),
            "chat.main"
        );
        let refreshed_app_token = first_action_token(after_unload.views()[0].tree());
        assert_ne!(refreshed_app_token, app_token);

        let plugin_rejected = expect_err(
            dispatch_action(&runtime, &session, plugin_token, "hi"),
            "unloaded plugin token",
        );
        assert_eq!(plugin_rejected.code(), RuntimeErrorCode::UiActionRejected);
        let stale_app = expect_err(
            dispatch_action(&runtime, &session, app_token, "hi"),
            "old peer token after unload",
        );
        assert_eq!(stale_app.code(), RuntimeErrorCode::UiActionRejected);
        expect_ok(
            dispatch_action(&runtime, &session, refreshed_app_token, "hi"),
            "refreshed peer token",
        );
        assert_eq!(
            ui_counter(&runtime, &session, &instance_id, "lua.ui.counter"),
            1
        );
        assert_eq!(ui_snapshot(&instance).revision(), 4);
        expect_ok(
            session.block_on(runtime.stop_app(&instance_id)),
            "stopping the app after unload",
        );
    }

    #[test]
    fn reloading_a_plugin_revokes_its_local_ui_assets_and_never_reuses_identities() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let plugin_package = LuaPackage::new("lua.ui.asset.reload.plugin", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                "freya.app.command('noop', function() return true end)",
                "@lua.ui.asset.reload.plugin/init.lua",
            ),
        );
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.asset.reload.host"),
            vec![plugin_package],
        );
        let plugin_name = "lua.ui.asset.reload.plugin";
        let before = expect_ok(
            runtime.capability_subject(&instance_id, plugin_name),
            "subject before reload",
        );
        let pixels = match UiAssetPixels::from_rgba(1, 1, vec![5, 5, 5, 5]) {
            Ok(pixels) => pixels,
            Err(error) => panic!("test pixels must be valid: {error}"),
        };
        let first_id = expect_ok(
            runtime.register_local_ui_asset(&instance_id, plugin_name, "logo", pixels.clone()),
            "register first asset",
        );
        let first_handle = match instance.ui.assets().resolve_name(
            &instance.id,
            before.scope_id(),
            before.plugin_id(),
            before.generation(),
            "logo",
        ) {
            Some(handle) => handle,
            None => panic!("the live activation must resolve its registered asset"),
        };
        assert!(instance
            .ui
            .assets()
            .resolve_tree_asset(
                &instance.id,
                before.scope_id(),
                before.plugin_id(),
                before.generation(),
                &first_handle,
            )
            .is_ok());

        let plugin_id = PluginId::new(plugin_name);
        let factory = match instance.package_factory(&plugin_id) {
            Some(factory) => factory,
            None => panic!("the mounted plugin factory must exist"),
        };
        let _outcome = expect_ok(
            session.block_on(state.kernel.reload_in(instance.scope.id(), factory)),
            "reload the private plugin",
        );
        let after = expect_ok(
            runtime.capability_subject(&instance_id, plugin_name),
            "subject after reload",
        );
        assert_ne!(
            before.generation(),
            after.generation(),
            "reload allocates a fresh activation generation"
        );
        let stale = match instance.ui.assets().resolve_tree_asset(
            &instance.id,
            before.scope_id(),
            before.plugin_id(),
            before.generation(),
            &first_handle,
        ) {
            Ok(_) => panic!("the replaced generation's asset handle must be revoked"),
            Err(error) => error,
        };
        assert_eq!(stale.code(), RuntimeErrorCode::UiTreeInvalid);

        let second_id = expect_ok(
            runtime.register_local_ui_asset(&instance_id, plugin_name, "logo", pixels),
            "register the same name in the new generation",
        );
        assert_ne!(first_id, second_id, "asset identities must never be reused");
        let second_handle = match instance.ui.assets().resolve_name(
            &instance.id,
            after.scope_id(),
            after.plugin_id(),
            after.generation(),
            "logo",
        ) {
            Some(handle) => handle,
            None => panic!("the reloaded activation must resolve its new asset"),
        };
        assert_ne!(
            first_handle, second_handle,
            "a revoked handle must never be reissued"
        );
        assert!(instance
            .ui
            .assets()
            .resolve_tree_asset(
                &instance.id,
                before.scope_id(),
                before.plugin_id(),
                before.generation(),
                &first_handle,
            )
            .is_err());
        assert!(instance
            .ui
            .assets()
            .resolve_tree_asset(
                &instance.id,
                after.scope_id(),
                after.plugin_id(),
                after.generation(),
                &second_handle,
            )
            .is_ok());
        expect_ok(
            session.block_on(runtime.stop_app(&instance_id)),
            "stop the reloaded app",
        );
    }

    #[test]
    fn runtime_reload_plugin_replaces_ui_targets_revokes_old_assets_and_rejects_old_tokens() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let (instance_id, instance) = start_ui_app(
            &runtime,
            &session,
            ui_action_app("lua.ui.runtime.reload.host"),
            vec![ui_panel_plugin()],
        );
        let initial = ui_snapshot(&instance);
        assert_eq!(initial.revision(), 2);
        let old_panel_token = first_action_token(initial.views()[1].tree());
        let old_generation = match instance.ui.target(&UiContributionId::from("panel.main")) {
            Some(target) => target.generation(),
            None => panic!("the old panel target must be committed"),
        };
        let old_subject = expect_ok(
            runtime.capability_subject(&instance_id, "lua.ui.panel"),
            "old plugin subject",
        );
        assert_eq!(old_subject.generation(), old_generation);
        let pixels = match UiAssetPixels::from_rgba(1, 1, vec![4, 4, 4, 4]) {
            Ok(pixels) => pixels,
            Err(error) => panic!("valid pixels: {error}"),
        };
        let _old_asset = expect_ok(
            runtime.register_local_ui_asset(&instance_id, "lua.ui.panel", "logo", pixels.clone()),
            "register old asset",
        );
        let old_handle = match instance.ui.assets().resolve_name(
            &instance.id,
            old_subject.scope_id(),
            old_subject.plugin_id(),
            old_generation,
            "logo",
        ) {
            Some(handle) => handle,
            None => panic!("old asset must resolve"),
        };
        assert!(instance
            .ui
            .assets()
            .resolve_tree_asset(
                &instance.id,
                old_subject.scope_id(),
                old_subject.plugin_id(),
                old_generation,
                &old_handle,
            )
            .is_ok());

        let v2_source = UI_PANEL_SOURCE.replace("panel \" .. toggles", "panel two \" .. toggles");
        let replacement = LuaPackage::new("lua.ui.panel", "2.0.0")
            .provide("lua.ui.panel.counter")
            .with_source(freya_lua_host::PackageSource::inline(
                v2_source,
                "@lua.ui.panel/v2/init.lua",
            ));
        let outcome = expect_ok(
            session.block_on(runtime.reload_plugin(&instance_id, replacement)),
            "runtime reload_plugin",
        );
        assert_eq!(outcome.previous_generation(), old_generation);
        assert_ne!(outcome.generation(), old_generation);
        let after = ui_snapshot(&instance);
        assert_eq!(after.views().len(), 2);
        assert!(format!("{:?}", after.views()[1].tree()).contains("panel two"));
        assert_eq!(
            instance
                .ui
                .target(&UiContributionId::from("panel.main"))
                .map(|target| target.generation()),
            Some(outcome.generation())
        );
        let stale = expect_err(
            dispatch_action(&runtime, &session, old_panel_token, "toggle"),
            "old plugin token after runtime reload",
        );
        assert_eq!(stale.code(), RuntimeErrorCode::UiActionRejected);
        let revoked = match instance.ui.assets().resolve_tree_asset(
            &instance.id,
            old_subject.scope_id(),
            old_subject.plugin_id(),
            old_generation,
            &old_handle,
        ) {
            Ok(_) => panic!("the replaced generation asset handle must be revoked"),
            Err(error) => error,
        };
        assert_eq!(revoked.code(), RuntimeErrorCode::UiTreeInvalid);
        let new_factory = match instance.package_factory(&PluginId::new("lua.ui.panel")) {
            Some(factory) => factory,
            None => panic!("the reloaded factory must be retained"),
        };
        assert!(new_factory
            .active_runtime_for_generation(old_generation)
            .is_none());
        assert!(new_factory
            .active_runtime_for_generation(outcome.generation())
            .is_some());
        let _new_asset = expect_ok(
            runtime.register_local_ui_asset(&instance_id, "lua.ui.panel", "logo", pixels),
            "register the same asset name after runtime reload",
        );
        let refreshed = ui_snapshot(&instance);
        let new_token = first_action_token(refreshed.views()[1].tree());
        expect_ok(
            dispatch_action(&runtime, &session, new_token, "toggle"),
            "new plugin token after runtime reload",
        );
        expect_ok(
            session.block_on(runtime.stop_app(&instance_id)),
            "stop after runtime reload",
        );
    }

    #[test]
    fn unloading_a_plugin_revokes_its_jobs_and_wakes_waiters() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let app = LuaPackage::new("lua.jobs.unload.app", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                "freya.app.command(\"ready\", function() return { ready = true } end)",
                "@lua.jobs.unload.app/init.lua",
            ),
        );
        let plugin = LuaPackage::new("lua.jobs.unload.plugin", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                "freya.app.command(\"noop\", function() return true end)",
                "@lua.jobs.unload.plugin/init.lua",
            ),
        );
        let instance_id = expect_ok(
            session.block_on(runtime.start_app(app, vec![plugin])),
            "start_app",
        );
        let instance = registered_instance(&state, &instance_id);
        let spec = expect_ok(JobSpec::new("plugin-job", HostValue::Null), "job spec");
        let handle =
            expect_ok(
                runtime.submit_job(
                    &instance_id,
                    "lua.jobs.unload.plugin",
                    spec,
                    |_context, _input| {
                        Box::pin(std::future::pending::<Result<HostValue, JobFailure>>())
                    },
                ),
                "submit plugin job",
            );
        let job_id = handle.job_id();
        let record = expect_ok(runtime.job(&job_id), "job record before unload");
        assert_eq!(record.plugin_id().as_str(), "lua.jobs.unload.plugin");
        expect_ok(
            session.block_on(
                state
                    .kernel
                    .unload_in(instance.scope.id(), PluginId::new("lua.jobs.unload.plugin")),
            ),
            "unloading the job plugin",
        );
        let error = expect_err(session.block_on(handle.wait()), "unloaded plugin job wait");
        assert_eq!(error.code(), RuntimeErrorCode::JobCancelled);
        let gone = expect_err(runtime.job(&job_id), "revoked plugin job record");
        assert_eq!(gone.code(), RuntimeErrorCode::JobNotFound);
        assert!(expect_ok(runtime.list_jobs(&instance_id), "list jobs").is_empty());
        let late_spec = expect_ok(JobSpec::new("late", HostValue::Null), "job spec");
        let late = expect_err(
            runtime.submit_job(
                &instance_id,
                "lua.jobs.unload.plugin",
                late_spec,
                |_context, _input| Box::pin(async { Ok(HostValue::Null) }),
            ),
            "late submission to unloaded plugin",
        );
        assert_eq!(late.code(), RuntimeErrorCode::JobRejected);
        expect_ok(
            session.block_on(runtime.stop_app(&instance_id)),
            "stop app after job plugin unload",
        );
    }

    #[test]
    fn job_dispatcher_rejects_missing_caller_context_and_maps_job_errors() {
        use freya_lua_host::{HostDispatcher, HostJobRequest};

        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let app = LuaPackage::new("lua.jobs.context.app", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                "freya.app.command(\"ready\", function() return { ready = true } end)",
                "@lua.jobs.context.app/init.lua",
            ),
        );
        let instance_id = expect_ok(
            session.block_on(runtime.start_app(app, Vec::new())),
            "start_app",
        );
        let dispatcher = RuntimeDispatcher {
            state: Arc::downgrade(&state),
        };
        let context = CallContext::new();
        let request = HostJobRequest {
            label: "no-context".to_owned(),
            input: HostValue::Null,
            callback: 1,
        };
        let submit = match dispatcher.submit_job(request, &context) {
            Ok(_) => panic!("a job submission without caller identity must be rejected"),
            Err(error) => error,
        };
        assert_eq!(submit.code(), freya_lua_host::LuaHostErrorCode::JobRejected);
        let status = match dispatcher.job_status(1, &context) {
            Ok(_) => panic!("a job status query without caller identity must be rejected"),
            Err(error) => error,
        };
        assert_eq!(status.code(), freya_lua_host::LuaHostErrorCode::JobRejected);
        let cancel = match dispatcher.cancel_job(1, &context) {
            Ok(_) => panic!("a job cancellation without caller identity must be rejected"),
            Err(error) => error,
        };
        assert_eq!(cancel.code(), freya_lua_host::LuaHostErrorCode::JobRejected);
        let list = match dispatcher.list_jobs(&context) {
            Ok(_) => panic!("a job listing without caller identity must be rejected"),
            Err(error) => error,
        };
        assert_eq!(list.code(), freya_lua_host::LuaHostErrorCode::JobRejected);
        assert_eq!(
            dispatcher
                .submit_job(
                    HostJobRequest {
                        label: "no-context".to_owned(),
                        input: HostValue::Null,
                        callback: 1,
                    },
                    &context.with_instance(instance_id.as_str()),
                )
                .map(|_| ())
                .map_err(|error| error.code()),
            Err(freya_lua_host::LuaHostErrorCode::JobRejected)
        );
        expect_ok(
            session.block_on(runtime.stop_app(&instance_id)),
            "stop app for context test",
        );
    }

    #[test]
    fn invalidate_ui_rejects_missing_or_cross_instance_call_contexts() {
        use freya_lua_host::HostDispatcher;

        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let dispatcher = RuntimeDispatcher {
            state: Arc::downgrade(&state),
        };
        let first_app = LuaPackage::new("lua.ui.invalidate.first", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                r#"
                freya.ui.view("first.view", { slot = "main" }, function()
                    return { type = "text", key = "root", text = "first" }
                end)
                "#,
                "@lua.ui.invalidate.first/init.lua",
            ),
        );
        let second_app = LuaPackage::new("lua.ui.invalidate.second", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                r#"
                freya.ui.view("second.view", { slot = "main" }, function()
                    return { type = "text", key = "root", text = "second" }
                end)
                "#,
                "@lua.ui.invalidate.second/init.lua",
            ),
        );
        let first_id = expect_ok(
            session.block_on(runtime.start_app(first_app, Vec::new())),
            "starting the first instance",
        );
        let second_id = expect_ok(
            session.block_on(runtime.start_app(second_app, Vec::new())),
            "starting the second instance",
        );
        let first = registered_instance(&state, &first_id);

        let missing_instance = CallContext::new().with_plugin("lua.ui.invalidate.first");
        let error = expect_err(
            dispatcher.invalidate_ui("first.view", &missing_instance),
            "invalidate without instance identity",
        );
        assert_eq!(
            error.code(),
            freya_lua_host::LuaHostErrorCode::HostUnavailable
        );

        let cross_instance = CallContext::new()
            .with_instance(second_id.as_str())
            .with_plugin("lua.ui.invalidate.second");
        let error = expect_err(
            dispatcher.invalidate_ui("first.view", &cross_instance),
            "invalidate from the other instance",
        );
        assert_eq!(
            error.code(),
            freya_lua_host::LuaHostErrorCode::UiViewNotFound
        );

        let valid = CallContext::new()
            .with_instance(first_id.as_str())
            .with_plugin("lua.ui.invalidate.first");
        expect_ok(
            dispatcher.invalidate_ui("first.view", &valid),
            "valid invalidation",
        );
        let rendered = expect_ok(
            session.block_on(runtime.wait_ui_snapshot(&first_id, 1)),
            "waiting for the invalidated view",
        );
        assert_eq!(
            rendered.revision(),
            2,
            "the valid invalidation settled on the owning instance"
        );
        assert_eq!(ui_snapshot(&first).revision(), 2);
        expect_ok(
            session.block_on(runtime.stop_app(&first_id)),
            "stopping the first instance",
        );
        expect_ok(
            session.block_on(runtime.stop_app(&second_id)),
            "stopping the second instance",
        );
    }

    #[test]
    fn resolve_ui_asset_fails_closed_for_foreign_contexts_and_capability_denials() {
        use freya_lua_host::{HostDispatcher, LuaHostErrorCode};

        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let dispatcher = RuntimeDispatcher {
            state: Arc::downgrade(&state),
        };
        let first_id = expect_ok(
            session.block_on(runtime.start_app(simple_app("lua.ui.asset.first"), Vec::new())),
            "starting the first instance",
        );
        let second_id = expect_ok(
            session.block_on(runtime.start_app(simple_app("lua.ui.asset.second"), Vec::new())),
            "starting the second instance",
        );
        let pixels = match UiAssetPixels::from_rgba(1, 1, vec![1, 2, 3, 4]) {
            Ok(pixels) => pixels,
            Err(error) => panic!("test pixels must be valid: {error}"),
        };
        let _asset_id = expect_ok(
            runtime.register_local_ui_asset(&first_id, "lua.ui.asset.first", "logo", pixels),
            "registering the local asset",
        );

        let missing = CallContext::new();
        let error = expect_err(
            dispatcher.resolve_ui_asset("logo", &missing),
            "asset lookup without caller identity",
        );
        assert_eq!(error.code(), LuaHostErrorCode::UiAssetRejected);

        let foreign = CallContext::new()
            .with_app("lua.ui.asset.first")
            .with_instance(second_id.as_str())
            .with_plugin("lua.ui.asset.first");
        let error = expect_err(
            dispatcher.resolve_ui_asset("logo", &foreign),
            "asset lookup with a foreign instance",
        );
        assert_eq!(error.code(), LuaHostErrorCode::UiAssetRejected);

        let subject = expect_ok(
            runtime.capability_subject(&first_id, "lua.ui.asset.first"),
            "asset app subject",
        );
        let valid = CallContext::new()
            .with_app("lua.ui.asset.first")
            .with_instance(first_id.as_str())
            .with_plugin("lua.ui.asset.first")
            .with_activation_generation(activation_generation_token(subject.generation()));
        let undeclared = expect_err(
            dispatcher.resolve_ui_asset("logo", &valid),
            "asset lookup without a declared LocalAsset capability",
        );
        assert_eq!(undeclared.code(), LuaHostErrorCode::UiAssetRejected);
        assert!(undeclared.message().contains("CAPABILITY_UNDECLARED"));

        let _declared = expect_ok(
            runtime.declare_plugin_capabilities(
                &first_id,
                "lua.ui.asset.first",
                CapabilityDeclaration::new([CapabilityRequest::LocalAsset]),
            ),
            "declaring LocalAsset",
        );
        let unapproved = expect_err(
            dispatcher.resolve_ui_asset("logo", &valid),
            "asset lookup without host approval",
        );
        assert_eq!(unapproved.code(), LuaHostErrorCode::UiAssetRejected);
        assert!(unapproved.message().contains("CAPABILITY_DENIED"));

        let _approved = expect_ok(
            runtime.approve_plugin_capabilities(
                &first_id,
                "lua.ui.asset.first",
                [CapabilityGrant::LocalAsset],
            ),
            "approving LocalAsset",
        );
        let handle = expect_ok(
            dispatcher.resolve_ui_asset("logo", &valid),
            "authorized asset lookup",
        );
        match handle {
            Some(handle) => {
                assert!(!handle.is_empty());
                assert!(!handle.contains('/') && !handle.contains(':'));
            }
            None => panic!("the registered asset must resolve for its live activation"),
        }
        assert_eq!(
            expect_ok(
                dispatcher.resolve_ui_asset("missing", &valid),
                "missing asset lookup",
            ),
            None
        );

        let cancellation = Cancellation::new();
        cancellation.cancel();
        let cancelled_context = valid.clone().with_cancellation(cancellation);
        let cancelled = expect_err(
            dispatcher.resolve_ui_asset("logo", &cancelled_context),
            "asset lookup with a cancelled context",
        );
        assert_eq!(cancelled.code(), LuaHostErrorCode::Cancelled);

        expect_ok(
            session.block_on(runtime.stop_app(&first_id)),
            "stopping the first instance",
        );
        expect_ok(
            session.block_on(runtime.stop_app(&second_id)),
            "stopping the second instance",
        );
    }

    #[test]
    fn log_dispatcher_rejects_unbound_callers_cancellation_and_invalid_content_before_writing() {
        use freya_lua_host::{HostDispatcher, HostLogLevel, HostLogRecord, LuaHostErrorCode};

        let runtime = test_runtime();
        let session = current_thread_session();
        let state = Arc::clone(&runtime.handle.inner.state);
        let dispatcher = RuntimeDispatcher {
            state: Arc::downgrade(&state),
        };
        let app_id = "lua.log.binding";
        let first_id = expect_ok(
            session.block_on(runtime.start_app(simple_app(app_id), Vec::new())),
            "starting the log binding app",
        );
        let second_id = expect_ok(
            session.block_on(runtime.start_app(simple_app("lua.log.binding.second"), Vec::new())),
            "starting the second log binding app",
        );
        let record = HostLogRecord {
            level: HostLogLevel::Info,
            message: "hello".to_owned(),
            fields: BTreeMap::new(),
        };
        let valid = CallContext::new()
            .with_app(app_id)
            .with_instance(first_id.as_str())
            .with_plugin(app_id);
        expect_ok(dispatcher.log(&record, &valid), "valid log call");
        assert_eq!(runtime.log_record_count(), 1);

        let invalid_callers = [
            ("missing identity", CallContext::new()),
            (
                "missing app",
                CallContext::new()
                    .with_instance(first_id.as_str())
                    .with_plugin(app_id),
            ),
            (
                "missing instance",
                CallContext::new().with_app(app_id).with_plugin(app_id),
            ),
            (
                "missing plugin",
                CallContext::new()
                    .with_app(app_id)
                    .with_instance(first_id.as_str()),
            ),
            (
                "foreign app",
                CallContext::new()
                    .with_app("lua.log.foreign")
                    .with_instance(first_id.as_str())
                    .with_plugin(app_id),
            ),
            (
                "unknown instance",
                CallContext::new()
                    .with_app(app_id)
                    .with_instance("freya.instance.404")
                    .with_plugin(app_id),
            ),
            (
                "cross-instance context",
                CallContext::new()
                    .with_app("lua.log.binding.second")
                    .with_instance(first_id.as_str())
                    .with_plugin("lua.log.binding.second"),
            ),
            (
                "unmounted plugin",
                CallContext::new()
                    .with_app(app_id)
                    .with_instance(first_id.as_str())
                    .with_plugin("lua.log.missing"),
            ),
            (
                "unknown run",
                CallContext::new()
                    .with_app(app_id)
                    .with_instance(first_id.as_str())
                    .with_plugin(app_id)
                    .with_run("freya.run.404"),
            ),
        ];
        for (label, context) in invalid_callers {
            let error = expect_err(dispatcher.log(&record, &context), label);
            assert_eq!(error.code(), LuaHostErrorCode::HostFailed, "{label}");
            assert!(
                error.message().contains("LOG_REJECTED"),
                "{label}: {}",
                error.message()
            );
            assert_eq!(runtime.log_record_count(), 1, "{label} wrote a record");
        }
        // The final case names a live foreign instance; it must also fail
        // closed rather than borrow that instance's identity.
        let foreign_live = CallContext::new()
            .with_app(app_id)
            .with_instance(second_id.as_str())
            .with_plugin(app_id);
        let error = expect_err(
            dispatcher.log(&record, &foreign_live),
            "foreign live instance",
        );
        assert_eq!(error.code(), LuaHostErrorCode::HostFailed);
        assert!(error.message().contains("LOG_REJECTED"));
        assert_eq!(runtime.log_record_count(), 1);

        let cancellation = Cancellation::new();
        cancellation.cancel();
        let cancelled = valid.clone().with_cancellation(cancellation);
        let error = expect_err(dispatcher.log(&record, &cancelled), "cancelled log");
        assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
        assert_eq!(runtime.log_record_count(), 1);

        let oversized_message = HostLogRecord {
            level: HostLogLevel::Info,
            message: "x".repeat(state.value_limits.max_string_bytes + 1),
            fields: BTreeMap::new(),
        };
        let error = expect_err(
            dispatcher.log(&oversized_message, &valid),
            "oversized log message",
        );
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
        assert_eq!(runtime.log_record_count(), 1);

        let oversized_fields = HostLogRecord {
            level: HostLogLevel::Info,
            message: "ok".to_owned(),
            fields: (0..=state.value_limits.max_items)
                .map(|index| (format!("k{index}"), HostValue::Null))
                .collect(),
        };
        let error = expect_err(
            dispatcher.log(&oversized_fields, &valid),
            "oversized log fields",
        );
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
        assert_eq!(runtime.log_record_count(), 1);

        let non_finite = HostLogRecord {
            level: HostLogLevel::Info,
            message: "ok".to_owned(),
            fields: BTreeMap::from([("value".to_owned(), HostValue::Float(f64::NAN))]),
        };
        let error = expect_err(dispatcher.log(&non_finite, &valid), "non-finite log field");
        assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);
        assert_eq!(runtime.log_record_count(), 1);

        expect_ok(
            dispatcher.log(&record, &valid),
            "valid log after rejected calls",
        );
        let records = runtime.log_records();
        assert_eq!(
            records
                .iter()
                .map(|record| record.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );

        expect_ok(
            session.block_on(runtime.stop_app(&first_id)),
            "stopping the first log binding app",
        );
        let error = expect_err(dispatcher.log(&record, &valid), "stopped instance context");
        assert_eq!(error.code(), LuaHostErrorCode::HostFailed);
        assert!(error.message().contains("LOG_REJECTED"));
        assert_eq!(runtime.log_record_count(), 2);
        expect_ok(
            session.block_on(runtime.stop_app(&second_id)),
            "stopping the second log binding app",
        );
    }

    fn view_text_for_test(tree: &UiTree) -> String {
        match tree.root() {
            UiNode::Text { text, .. } => text.clone(),
            _ => panic!("the test view must be a text root"),
        }
    }

    #[test]
    fn cancelling_a_run_record_marks_cancelling_and_clears_queued_input() {
        let limits = ValueLimits::default();
        let mut inputs = RunInputQueue::new(2);
        expect_ok(
            inputs.push(HostValue::String("pending".to_owned()), &limits),
            "queueing one input",
        );
        assert_eq!(inputs.len(), 1);
        let cancellation = Cancellation::new();
        let run = RunId::from_name(KernelName::from_string("freya.run.record.test".to_owned()));
        let events = Arc::new(RunEventStream::new(
            run.clone(),
            AppInstanceId::from_name(KernelName::from_string(
                "freya.instance.record.test".to_owned(),
            )),
            Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY,
        ));
        let mut record = RunRecord {
            run,
            instance: KernelName::from_string("freya.instance.record.test".to_owned()),
            plugin: KernelName::from_string("lua.record.test".to_owned()),
            generation: Generation::allocate(),
            cancellation: cancellation.clone(),
            state: RunState::Running,
            inputs,
            events,
        };
        let event_log = EventLogService::in_memory();
        record.cancel(&event_log);
        assert_eq!(record.state, RunState::Cancelling);
        assert_eq!(record.inputs.len(), 0);
        assert!(cancellation.is_cancelled());
        let mut subscription = record.events.subscribe(RunEventSequence::FIRST);
        record.cancel(&event_log);
        let waker = CountingWaker::new();
        let waker = waker.waker();
        let mut observed = Vec::new();
        for _ in 0..2 {
            let mut future = Box::pin(subscription.next_event());
            let mut context = Context::from_waker(&waker);
            match future.as_mut().poll(&mut context) {
                Poll::Ready(RunEventStreamOutcome::Event(event)) => {
                    observed.push(event.kind().clone());
                }
                other => panic!("expected a retained lifecycle event, got {other:?}"),
            }
        }
        assert_eq!(
            observed,
            vec![
                RunEventKind::State(RunState::Running),
                RunEventKind::State(RunState::Cancelling),
            ],
            "cancelling emits one state event and a repeated cancel emits none"
        );
    }

    #[test]
    fn identities_are_unique_and_readable() {
        let state = RuntimeState::new(
            Provider::new(Arc::new(
                match ScriptedGenerator::with_text("scripted/model", "hi") {
                    Ok(generator) => generator,
                    Err(error) => panic!("{error}"),
                },
            )),
            ValueLimits::default(),
            Runtime::DEFAULT_RUN_INPUT_CAPACITY,
            Runtime::DEFAULT_INTERACTION_CAPACITY,
            JobLimits::default(),
            Arc::new(EventLogService::in_memory()),
            CapabilityBackends::new(),
        );
        let first = state.allocate_instance();
        let second = state.allocate_instance();
        assert_ne!(first, second);
        assert!(first.as_str().starts_with("freya.instance."));
        let first_run = state.allocate_run();
        let second_run = state.allocate_run();
        assert_ne!(first_run, second_run);
        assert!(first_run.as_str().starts_with("freya.run."));
    }

    #[test]
    fn stop_app_wins_a_race_with_an_in_flight_start_run_and_leaves_no_run_record() {
        let runtime = test_runtime();
        let session = current_thread_session();
        let handle = runtime.handle();
        let instance = match session
            .block_on(handle.start_app(simple_app("lua.race.start-stop"), Vec::new()))
        {
            Ok(instance) => instance,
            Err(error) => panic!("the race test app did not start: {error}"),
        };
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let run_handle = handle.clone();
        let run_instance = instance.clone();
        let starter = std::thread::spawn(move || {
            run_handle
                .start_run_with_observation(&run_instance, "run", HostValue::Null, move |run_id| {
                    let _sent = entered_tx.send(run_id.clone());
                    let _resumed = resume_rx.recv_timeout(Duration::from_secs(10));
                })
                .map(|_handle| ())
        });
        let run_id = match entered_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(run_id) => run_id,
            Err(error) => panic!("start_run never reached the interleaving seam: {error}"),
        };
        match session.block_on(handle.stop_app(&instance)) {
            Ok(_report) => {}
            Err(error) => panic!("stop_app failed: {error}"),
        }
        let _resumed = resume_tx.send(());
        let start_result = match starter.join() {
            Ok(result) => result,
            Err(_) => panic!("the start_run thread panicked"),
        };
        let error = match start_result {
            Err(error) => error,
            Ok(()) => panic!("a start_run that lost the race must be rejected"),
        };
        assert_eq!(error.code(), RuntimeErrorCode::InstanceStopped);
        assert!(!handle.is_run_active(&run_id));
        let stream = match RuntimeHandle::run_event_stream(&run_id) {
            Ok(stream) => stream,
            Err(error) => panic!("the run stream identity must be valid: {error}"),
        };
        assert_eq!(
            handle
                .inner
                .state
                .event_log
                .latest_sequence(&instance, &stream),
            None,
            "a stopped instance must have no durable Running fact for the rejected run"
        );
    }
    #[test]
    fn a_job_cancelled_before_its_work_is_polled_never_invokes_the_closure() {
        let runtime = Runtime::without_provider();
        let session = current_thread_session();
        let app = simple_app("lua.jobs.pre-cancel");
        let (instance_id, instance) = start_ui_app(&runtime, &session, app, Vec::new());
        let state = Arc::clone(&runtime.handle.inner.state);
        let app_id = instance.app_factory().package().id().clone();
        let (_instance, plugin, generation) = match state.resolve_job_binding(&instance_id, app_id)
        {
            Ok(binding) => binding,
            Err(error) => panic!("resolve job binding: {error}"),
        };
        let spec = match JobSpec::new("cancel-before-work", HostValue::Null) {
            Ok(spec) => spec,
            Err(error) => panic!("job spec: {error}"),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let work_calls = Arc::clone(&calls);
        let work: JobWork = Box::new(move |_context, _input| {
            let _previous = work_calls.fetch_add(1, Ordering::AcqRel);
            Box::pin(async { Ok(HostValue::Null) })
        });
        let (receipt, _handle) = match instance.jobs.submit(plugin.clone(), generation, spec, work)
        {
            Ok(submitted) => submitted,
            Err(error) => panic!("submit job: {error}"),
        };
        let mut ready = instance.jobs.start_ready();
        let started = match ready.pop() {
            Some(started) => started,
            None => panic!("the submitted job must be ready"),
        };
        assert!(ready.is_empty());
        started.context.cancellation().cancel();
        state.spawn_job_task(instance_id.clone(), Arc::clone(&instance.jobs), started);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match instance
                .jobs
                .record_for_binding(&plugin, generation, receipt.job_id())
            {
                Ok(record) if record.state() == crate::jobs::JobState::Cancelled => break,
                Ok(_) | Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::yield_now();
                }
                other => panic!("the pre-cancelled job did not settle as cancelled: {other:?}"),
            }
        }
        assert_eq!(
            calls.load(Ordering::Acquire),
            0,
            "a job cancelled before its first poll must not invoke the work closure"
        );
        session
            .block_on(runtime.stop_app(&instance_id))
            .unwrap_or_else(|error| {
                panic!("stop app: {error}");
            });
    }
}
