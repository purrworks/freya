//! The Rust capability seam a Lua realm calls through.
//!
//! The dispatcher is injected by the runtime that owns the realm. A Lua
//! package can call `freya.llm.generate`, `freya.tools.invoke`,
//! `freya.ui.invalidate`, `freya.ui.asset`, `freya.log.*`, `freya.run.take_input`,
//! `freya.approval.request`, `freya.prompt.collect`, `freya.hooks.invoke`,
//! `freya.services.call`, `freya.jobs.*`, `freya.storage.app.*` /
//! `freya.storage.instance.*`, `freya.network.request`, `freya.process.run`,
//! awaitable `freya.events.emit` or `freya.async.sleep`, but it never supplies
//! the caller identity: the realm attaches the [`CallContext`] that the Rust
//! caller created for the invocation. A context carries the execution
//! identity, activation generation token and, for a delegated service
//! callback, the original caller's [`CallPrincipal`]; all of them are owned by
//! Rust and opaque to Lua. Host async work settles a [`HostContinuation`]
//! instead of blocking the realm owner thread.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::cancel::Cancellation;
use crate::continuation::HostContinuation;
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::registration::{CallbackId, LuaBackendHookMode, LuaEventMode, LuaEventScope};
use crate::value::HostValue;

/// The original capability principal a delegated Lua callback acts for.
///
/// Rust constructs this value when one live Lua activation invokes another
/// activation's service on its behalf. It is opaque to the Lua host: only the
/// runtime layer interprets the identity strings, and Lua cannot read or
/// modify them. Capability authorization checks use the principal's app,
/// instance, plugin, activation generation and kernel scope, while the
/// callback's own [`CallContext`] identities still name the executing
/// activation for lifecycle, UI, interaction and job binding. A callee's own
/// grants are never added to a delegated principal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallPrincipal {
    app: String,
    instance: String,
    plugin: String,
    generation: String,
    scope: String,
}

impl CallPrincipal {
    /// Creates a principal from Rust-owned opaque identity strings.
    pub fn new(
        app: impl Into<String>,
        instance: impl Into<String>,
        plugin: impl Into<String>,
        generation: impl Into<String>,
        scope: impl Into<String>,
    ) -> Self {
        Self {
            app: app.into(),
            instance: instance.into(),
            plugin: plugin.into(),
            generation: generation.into(),
            scope: scope.into(),
        }
    }

    /// Returns the application identity that owns the original caller.
    pub fn app_id(&self) -> &str {
        &self.app
    }

    /// Returns the app-instance identity that owns the original caller.
    pub fn instance_id(&self) -> &str {
        &self.instance
    }

    /// Returns the plugin identity of the original caller activation.
    pub fn plugin_id(&self) -> &str {
        &self.plugin
    }

    /// Returns the opaque activation generation of the original caller.
    pub fn generation(&self) -> &str {
        &self.generation
    }

    /// Returns the opaque kernel scope identity of the original caller.
    pub fn scope_id(&self) -> &str {
        &self.scope
    }
}

/// The Rust-owned identity attached to one Lua invocation.
///
/// Lua cannot construct or modify this value. It is formed by the host before
/// a callback runs and is used for every host request made by that callback.
/// The identities are opaque text owned by the runtime layer; the Lua host
/// does not interpret them.
///
/// The `app_id`, `instance_id`, `plugin_id` and `activation_generation` fields
/// name the executing activation. A delegated service callback additionally
/// carries the original caller's [`CallPrincipal`] so host capability checks
/// and rechecks evaluate the original caller instead of borrowing the
/// callee's own grants. The runtime verifies the activation generation against
/// the live published activation and rejects staged, stale or revoked
/// generation bindings before any host operation runs.
#[derive(Clone, Debug, Default)]
pub struct CallContext {
    app: Option<String>,
    instance: Option<String>,
    run: Option<String>,
    plugin: Option<String>,
    activation_generation: Option<String>,
    delegated_principal: Option<CallPrincipal>,
    cancellation: Cancellation,
}

impl CallContext {
    /// Creates a context with no identity and a fresh cancellation token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the application identity, when the call belongs to one.
    pub fn app_id(&self) -> Option<&str> {
        self.app.as_deref()
    }

    /// Returns the app-instance identity, when the call belongs to one.
    pub fn instance_id(&self) -> Option<&str> {
        self.instance.as_deref()
    }

    /// Returns the run identity, when the call belongs to one.
    pub fn run_id(&self) -> Option<&str> {
        self.run.as_deref()
    }

    /// Returns the plugin identity that owns the Lua callback.
    pub fn plugin_id(&self) -> Option<&str> {
        self.plugin.as_deref()
    }

    /// Returns the opaque activation generation token of the executing plugin.
    ///
    /// The runtime attaches the token when it builds the activation context;
    /// Lua cannot set or read it.
    pub fn activation_generation(&self) -> Option<&str> {
        self.activation_generation.as_deref()
    }

    /// Returns the original caller principal when this callback executes a
    /// delegated service call.
    pub fn delegated_principal(&self) -> Option<&CallPrincipal> {
        self.delegated_principal.as_ref()
    }

    /// Returns the cancellation token shared with the Rust caller.
    pub const fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }

    /// Returns whether the Rust caller has cancelled the invocation.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Sets the application identity.
    pub fn with_app(mut self, app: impl Into<String>) -> Self {
        self.app = Some(app.into());
        self
    }

    /// Sets the app-instance identity.
    pub fn with_instance(mut self, instance: impl Into<String>) -> Self {
        self.instance = Some(instance.into());
        self
    }

    /// Sets the run identity.
    pub fn with_run(mut self, run: impl Into<String>) -> Self {
        self.run = Some(run.into());
        self
    }

    /// Sets the plugin identity that owns the callback.
    pub fn with_plugin(mut self, plugin: impl Into<String>) -> Self {
        self.plugin = Some(plugin.into());
        self
    }

    /// Sets the opaque activation generation token of the executing plugin.
    pub fn with_activation_generation(mut self, generation: impl Into<String>) -> Self {
        self.activation_generation = Some(generation.into());
        self
    }

    /// Sets the original caller principal of a delegated service callback.
    pub fn with_delegated_principal(mut self, principal: CallPrincipal) -> Self {
        self.delegated_principal = Some(principal);
        self
    }

    /// Replaces the cancellation token.
    pub fn with_cancellation(mut self, cancellation: Cancellation) -> Self {
        self.cancellation = cancellation;
        self
    }
}

/// One model call requested by a Lua package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostLlmRequest {
    /// The user prompt.
    pub prompt: String,
    /// Optional system instruction.
    pub system: Option<String>,
    /// Optional `vendor/name` model reference.
    pub model: Option<String>,
    /// Optional generated-token ceiling.
    pub max_output_tokens: Option<u32>,
}

impl HostLlmRequest {
    /// Creates a request for one prompt.
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            system: None,
            model: None,
            max_output_tokens: None,
        }
    }
}

/// One tool call the model requested.
#[derive(Clone, Debug, PartialEq)]
pub struct HostToolCall {
    /// The provider-assigned call identity.
    pub id: String,
    /// The tool name.
    pub name: String,
    /// The decoded argument object.
    pub arguments: HostValue,
}

/// The model answer returned to Lua.
#[derive(Clone, Debug, PartialEq)]
pub struct HostLlmResponse {
    /// The visible assistant text.
    pub text: String,
    /// The model that answered, as `vendor/name`.
    pub model: String,
    /// The provider stop reason, in lower-case form.
    pub finish: String,
    /// Tool calls the model requested.
    pub tool_calls: Vec<HostToolCall>,
}

/// The closed severity vocabulary of `freya.log`.
///
/// The lowercase spelling from [`HostLogLevel::as_str`] is the stable wire
/// spelling used by structured log hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostLogLevel {
    /// Detailed development diagnostics.
    Debug,
    /// Normal operational diagnostics.
    Info,
    /// Recoverable or unexpected conditions.
    Warn,
    /// Failed operations and invalid states.
    Error,
}

impl HostLogLevel {
    /// Returns the stable lowercase spelling of the level.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// One structured diagnostic record emitted by a Lua package through
/// `freya.log`.
///
/// The record contains only bounded Lua-provided data. Caller identity is
/// never part of the record: it travels separately in [`CallContext`], which
/// only Rust constructs, so Lua fields cannot spoof the application, instance,
/// run or plugin identity.
#[derive(Clone, Debug, PartialEq)]
pub struct HostLogRecord {
    /// The closed diagnostic level.
    pub level: HostLogLevel,
    /// The bounded UTF-8 diagnostic message.
    pub message: String,
    /// Bounded structured fields; an empty map when the Lua call omitted them.
    pub fields: BTreeMap<String, HostValue>,
}

/// One bounded background job submission requested by a Lua package.
///
/// The request carries only bounded plugin-provided data: a required label
/// bounded by [`Self::MAX_LABEL_BYTES`], a bounded input [`HostValue`] and the
/// realm-local [`CallbackId`] of the one-shot Lua work callback. The callback
/// value stays inside the owning realm and never crosses realms or a host
/// boundary; the host invokes it later on the realm owner thread with the
/// input value. Caller identity (app, instance, plugin, optional run and
/// cancellation) travels separately in the Rust-owned [`CallContext`], and
/// the runtime resolves the live plugin activation generation and kernel
/// scope from existing state, so Lua cannot name or forge an instance,
/// plugin, generation, scope or job identity.
#[derive(Clone, Debug, PartialEq)]
pub struct HostJobRequest {
    /// The required bounded plugin-defined job label.
    pub label: String,
    /// The bounded plugin-defined input passed to the work callback.
    pub input: HostValue,
    /// The realm-local callback identity of the one-shot work callback.
    pub callback: CallbackId,
}

impl HostJobRequest {
    /// Maximum UTF-8 byte length of a job label, matching the runtime
    /// `job/v1` protocol bound.
    pub const MAX_LABEL_BYTES: usize = 128;
}

/// One approval request a Lua package asks the host to present and answer.
///
/// The request carries only bounded human-readable text and a bounded
/// [`HostValue`] payload whose meaning belongs to the requesting package. The
/// host resolves the app instance, plugin activation generation, kernel scope,
/// optional run binding and any capability subject from the Rust-owned
/// [`CallContext`] passed to [`HostDispatcher::request_interaction`]; no
/// identity, token or decision field exists here, so a Lua request cannot
/// forge or widen its binding. `interaction/v1` currently defines one
/// interaction kind, approval, so this request is approval-specific.
#[derive(Clone, Debug, PartialEq)]
pub struct HostInteractionRequest {
    /// The required human-readable title bounded by [`Self::MAX_TITLE_BYTES`].
    pub title: String,
    /// The optional human-readable body bounded by [`Self::MAX_BODY_BYTES`].
    pub body: Option<String>,
    /// The bounded plugin-defined payload.
    pub payload: HostValue,
}

impl HostInteractionRequest {
    /// Maximum UTF-8 byte length of an interaction title, matching the
    /// `interaction/v1` protocol bound.
    pub const MAX_TITLE_BYTES: usize = 256;

    /// Maximum UTF-8 byte length of an interaction body, matching the
    /// `interaction/v1` protocol bound.
    pub const MAX_BODY_BYTES: usize = 4096;
}

/// One scoped live event emission requested by a Lua package.
///
/// The request carries only bounded plugin-provided data: the validated event
/// name, closed mode and scope selectors and the bounded payload. Caller
/// identity (app, instance, plugin, optional run and cancellation) travels
/// separately in the Rust-owned [`CallContext`], and the runtime resolves the
/// concrete kernel scope from live state, so Lua can neither name nor forge a
/// scope, instance, plugin or generation identity.
#[derive(Clone, Debug, PartialEq)]
pub struct HostEventEmission {
    /// The validated event name bounded like a registration name.
    pub name: String,
    /// The closed dispatch mode of the emitted event chain.
    pub mode: LuaEventMode,
    /// The closed scope selection resolved by the host.
    pub scope: LuaEventScope,
    /// The bounded event payload.
    pub payload: HostValue,
}

/// Maximum UTF-8 byte length of one `freya.storage` key or list prefix.
///
/// This matches the default `StorageLimits::max_key_bytes` of the
/// `freya-capabilities` storage adapter; a host with stricter configured
/// limits rejects with a structured `STORAGE_INVALID_KEY` error.
pub const MAX_STORAGE_KEY_BYTES: usize = 256;

/// Maximum byte length of one `freya.storage` list prefix.
///
/// A prefix obeys the same bound as a key and is validated as a literal key
/// prefix by the host storage backend.
pub const MAX_STORAGE_PREFIX_BYTES: usize = 256;

/// Maximum byte length of one `freya.storage` value.
///
/// This matches the default `StorageLimits::max_value_bytes` of the
/// `freya-capabilities` storage adapter and the default realm
/// [`ValueLimits`](crate::ValueLimits) string bound; a host with stricter
/// configured limits rejects with a structured quota error.
pub const MAX_STORAGE_VALUE_BYTES: usize = 1_048_576;

/// Maximum number of entries one `freya.storage` list call may request.
///
/// This matches the default `StorageLimits::max_list_entries` of the
/// `freya-capabilities` storage adapter; a host with a smaller configured list
/// bound rejects an out-of-range limit with a structured error.
pub const MAX_STORAGE_LIST_ENTRIES: usize = 256;

/// The closed storage namespace scope of one `freya.storage` scope module.
///
/// `freya.storage.app` selects [`HostStorageScope::App`] and
/// `freya.storage.instance` selects [`HostStorageScope::Instance`]. Lua never
/// supplies a scope argument, app identity, instance identity, plugin
/// identity, path, root or access token; the realm selects the fixed scope
/// module and the host resolves identity and authority from the Rust-owned
/// [`CallContext`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostStorageScope {
    /// App-private persistent storage shared by instances of the app.
    App,
    /// Ephemeral storage isolated to one app instance.
    Instance,
}

impl HostStorageScope {
    /// Returns the stable lowercase scope spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Instance => "instance",
        }
    }
}

/// One key and stored value length returned by a bounded storage list read.
///
/// A list entry carries only the validated key and the stored payload byte
/// length; stored value bytes are never included in a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostStorageEntry {
    /// The complete storage key relative to its namespace.
    pub key: String,
    /// The stored value payload length in bytes.
    pub bytes: usize,
}

/// Maximum UTF-8 byte length of one `freya.network` request host.
///
/// This matches the `NetworkHost::MAX_HOST_BYTES` validation rule of the
/// `freya-capabilities` network adapter and the runtime `capability/v1` host
/// vocabulary.
pub const MAX_NETWORK_HOST_BYTES: usize = 253;

/// Maximum byte length of one `freya.network` request payload.
///
/// This matches the default `NetworkLimits::max_request_bytes` of the
/// `freya-capabilities` network adapter and the default realm string bound; a
/// host with stricter configured limits rejects with a structured
/// `NETWORK_REQUEST_TOO_LARGE` error.
pub const MAX_NETWORK_PAYLOAD_BYTES: usize = 1_048_576;

/// Maximum byte length of one `freya.network` response payload.
///
/// This matches the default `NetworkLimits::max_response_bytes` of the
/// `freya-capabilities` network adapter. The runtime rejects a longer response
/// with a structured `NETWORK_RESPONSE_TOO_LARGE` error instead of truncating
/// it or returning it to Lua.
pub const MAX_NETWORK_RESPONSE_BYTES: usize = 4_194_304;

/// Maximum `freya.network` request timeout in milliseconds.
///
/// This matches the default `NetworkLimits::max_timeout` of the
/// `freya-capabilities` network adapter; a host with a stricter configured
/// limit rejects a longer timeout with a structured error.
pub const MAX_NETWORK_TIMEOUT_MS: u64 = 300_000;

/// Maximum UTF-8 byte length of one `freya.process.run` program key.
///
/// This matches the `freya-capabilities` process adapter program-key bound.
pub const MAX_PROCESS_PROGRAM_BYTES: usize = 128;

/// Maximum number of literal arguments in one `freya.process.run` request.
///
/// This matches the default `ProcessLimits::max_arguments` of the
/// `freya-capabilities` process adapter.
pub const MAX_PROCESS_ARGUMENTS: usize = 64;

/// Maximum total UTF-8 byte length of all `freya.process.run` arguments.
///
/// This matches the default `ProcessLimits::max_argument_bytes` of the
/// `freya-capabilities` process adapter.
pub const MAX_PROCESS_ARGUMENT_BYTES: usize = 8_192;

/// Maximum captured stdout bytes returned by one `freya.process.run` call.
///
/// This matches the default `ProcessLimits::max_stdout_bytes` of the
/// `freya-capabilities` process adapter.
pub const MAX_PROCESS_STDOUT_BYTES: usize = 1_048_576;

/// Maximum captured stderr bytes returned by one `freya.process.run` call.
///
/// This matches the default `ProcessLimits::max_stderr_bytes` of the
/// `freya-capabilities` process adapter.
pub const MAX_PROCESS_STDERR_BYTES: usize = 1_048_576;

/// Maximum `freya.process.run` timeout in milliseconds.
///
/// This matches the default `ProcessLimits::max_timeout` of the
/// `freya-capabilities` process adapter; a host with a stricter configured
/// limit rejects a longer timeout with a structured error.
pub const MAX_PROCESS_TIMEOUT_MS: u64 = 300_000;

/// One bounded host-scoped network request forwarded by the `freya.network`
/// SDK.
///
/// The request carries only the exact lowercase host, opaque payload bytes and
/// an optional positive timeout. It never carries an application, instance,
/// plugin, capability grant, access token, scheme, port, path, transport
/// setting or endpoint: the runtime resolves caller identity from the
/// Rust-owned [`CallContext`] and host configuration stays in the replaceable
/// network backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostNetworkRequest {
    /// The exact lowercase host requested by the Lua package.
    pub host: String,
    /// The opaque request payload bytes.
    pub payload: Vec<u8>,
    /// The explicit positive request timeout, when one was selected.
    pub timeout: Option<Duration>,
}

/// The sandbox boundary a `freya.process.run` request requires.
///
/// `HostPolicyOnly` accepts the host-policy process boundary that the
/// `freya-capabilities` process adapter enforces (executable allowlist, fixed
/// working directory, cleared host environment, argument validation, output
/// quotas, deadline, cancellation and direct-child reaping); it is not an OS
/// sandbox. `OsIsolation` requires OS sandbox isolation, which the shipped
/// adapter cannot guarantee and rejects fail closed with
/// `PROCESS_SANDBOX_UNAVAILABLE`. Lua cannot widen or forge the requirement,
/// and the host backend never silently downgrades it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostProcessSandbox {
    /// Accepts the documented host-policy process boundary only.
    HostPolicyOnly,
    /// Requires OS sandbox isolation that the backend must enforce or reject.
    OsIsolation,
}

impl HostProcessSandbox {
    /// Returns the stable lowercase spelling used by `freya.process.run`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostPolicyOnly => "host_policy_only",
            Self::OsIsolation => "os_isolation",
        }
    }
}

/// One bounded process request forwarded by the `freya.process` SDK.
///
/// The request names a host-allowlisted program key, literal argument strings,
/// an optional positive timeout and a closed sandbox requirement. It never
/// carries an executable path, working directory, environment variable,
/// capability grant, access token or runner identity: the host process policy
/// resolves all of those and the runtime resolves caller identity from the
/// Rust-owned [`CallContext`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostProcessRequest {
    /// The host-policy program key.
    pub program: String,
    /// The literal argument list.
    pub args: Vec<String>,
    /// The explicit positive process timeout, when one was selected.
    pub timeout: Option<Duration>,
    /// The sandbox boundary this request requires.
    pub sandbox: HostProcessSandbox,
}

/// One bounded captured process result returned by the host dispatcher.
///
/// The byte streams are opaque process output bounded by the runtime and
/// adapter quotas; a host never includes executable paths, environment values
/// or access tokens in the output or failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostProcessOutput {
    /// The captured stdout bytes.
    pub stdout: Vec<u8>,
    /// The captured stderr bytes.
    pub stderr: Vec<u8>,
    /// The platform exit code, when one was reported.
    pub exit_code: Option<i32>,
    /// Whether the process exited successfully.
    pub success: bool,
}

/// The operations a runtime provides to Lua packages.
pub trait HostDispatcher: Send + Sync {
    /// Runs one model call.
    ///
    /// # Errors
    ///
    /// The provider failed, the request is invalid or the caller cancelled.
    fn generate(
        &self,
        request: HostLlmRequest,
        context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError>;

    /// Runs one tool through the runtime's purr-kit registry.
    ///
    /// # Errors
    ///
    /// The tool is unknown, its execution failed or the caller cancelled.
    fn invoke_tool(
        &self,
        name: &str,
        arguments: &HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError>;

    /// Marks one UI view dirty so the runtime renders a fresh semantic tree.
    ///
    /// The default implementation reports that the capability is absent. A
    /// host without a UI coordinator therefore fails structurally with
    /// [`LuaHostErrorCode::HostUnavailable`] instead of silently accepting an
    /// invalidation that can never be scheduled. Runtime wiring of the UI
    /// coordinator overrides this method.
    ///
    /// # Errors
    ///
    /// The view id is invalid, the host does not support UI invalidation, the
    /// view is unknown or the caller cancelled.
    fn invalidate_ui(&self, _view_id: &str, _context: &CallContext) -> Result<(), LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide UI invalidation",
        ))
    }

    /// Resolves one host-assigned local UI asset name for the live caller.
    ///
    /// The Lua SDK calls this from `freya.ui.asset(name)` on the realm owner
    /// thread with a bounded name string. The host must resolve the live
    /// caller binding from the Rust-owned `context` (never from a Lua-supplied
    /// identity), require the caller's host-approved local asset capability,
    /// and return the opaque runtime-issued handle string for a local asset
    /// registered for that exact live app instance, kernel scope, plugin and
    /// activation generation, or `None` when the caller's live activation has
    /// no asset with that name. The host never interprets `name` as a
    /// filesystem path or URL and never returns raw pixels or a file path.
    ///
    /// The default implementation reports that local UI asset lookup is absent
    /// with [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides
    /// this method.
    ///
    /// # Errors
    ///
    /// The host does not support local UI assets, the caller binding is
    /// missing, foreign, stale, stopped or cancelled, the name is malformed or
    /// oversized, or the caller lacks a host-approved local asset capability.
    fn resolve_ui_asset(
        &self,
        _name: &str,
        _context: &CallContext,
    ) -> Result<Option<String>, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide local UI assets",
        ))
    }

    /// Emits one scoped live event and settles `continuation` when the
    /// kernel dispatch completes or is cancelled.
    ///
    /// The Lua SDK calls this from a tracked `freya.async` task after the
    /// task has recorded its wait; the realm owner thread returns to its
    /// command loop, so other callbacks (including handlers on the same
    /// realm) and realm close remain possible while the dispatch runs. The
    /// host must resolve the live caller binding from `context` (never from
    /// the request fields), validate the closed scope against live runtime
    /// state so a foreign, closed, stale or spoofed scope fails closed, and
    /// settle `continuation` exactly once:
    ///
    /// - `complete` with a bounded map carrying the runtime-assigned
    ///   `invoked` count, `stopped` flag, `failures` count and final
    ///   `payload`;
    /// - `fail` with [`LuaHostErrorCode::EventRejected`] when the caller
    ///   binding is missing, stale or foreign, the scope is closed or
    ///   invalid, or the dispatch is rejected;
    /// - `fail` with [`LuaHostErrorCode::Cancelled`] when the caller
    ///   cancelled before the dispatch completed.
    ///
    /// Returning `Err` fails the emission immediately without suspending the
    /// task and without using `continuation`. The default implementation
    /// reports that scoped event emission is absent with
    /// [`LuaHostErrorCode::HostUnavailable`] instead of pretending the event
    /// was delivered. Runtime wiring overrides this method.
    ///
    /// # Errors
    ///
    /// The host does not support scoped event emission, the caller context is
    /// missing or cancelled, or the request is invalid.
    fn emit_event(
        &self,
        _request: HostEventEmission,
        _continuation: HostContinuation,
        _context: &CallContext,
    ) -> Result<(), LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide scoped event emission",
        ))
    }

    /// Schedules one host timer for `freya.async.sleep`.
    ///
    /// The host owns the clock and must settle `continuation` exactly once with
    /// [`HostContinuation::complete`], [`HostContinuation::fail`] or
    /// [`HostContinuation::cancel`]. A timer may settle synchronously from
    /// inside this call or later from another thread; the realm queues the
    /// matching task resumption at most once. Returning `Err` fails the sleep
    /// immediately without suspending the task and without using the
    /// continuation. The default implementation reports that timers are
    /// absent with [`LuaHostErrorCode::HostUnavailable`] instead of silently
    /// blocking the realm owner thread.
    ///
    /// # Errors
    ///
    /// The host does not support timers, the request is invalid or the caller
    /// cancelled.
    fn schedule_timer(
        &self,
        _delay_ms: u64,
        _continuation: HostContinuation,
        _context: &CallContext,
    ) -> Result<(), LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide timers",
        ))
    }

    /// Records one structured diagnostic emitted by `freya.log`.
    ///
    /// The record is bounded by the realm's [`ValueLimits`](crate::ValueLimits)
    /// and the context carries the Rust-owned caller identity; Lua supplies
    /// only the level, message and fields. A host implementation must record
    /// into a bounded sink without blocking the realm owner thread,
    /// re-entering Lua or panicking, and must report an absent, failed or full
    /// sink with a structured error instead of silently dropping an accepted
    /// record. The default implementation reports that structured logging is
    /// absent with [`LuaHostErrorCode::HostUnavailable`].
    ///
    /// # Errors
    ///
    /// The host does not support structured logging, its sink failed or is
    /// full, or the caller cancelled.
    fn log(&self, _record: &HostLogRecord, _context: &CallContext) -> Result<(), LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide structured logging",
        ))
    }

    /// Registers one approval interaction request and settles `continuation`
    /// when the host resolves or revokes it.
    ///
    /// The Lua SDK calls this from a tracked `freya.async` task after the task
    /// has recorded its wait; the realm owner thread returns to its command
    /// loop, so another invocation and realm close stay possible while the
    /// request is pending. The host binds the request to the caller identity
    /// resolved from `context` (never from the request fields), validates the
    /// bounded title, body and payload, registers a pending interaction with a
    /// runtime-issued opaque token and must settle `continuation` exactly once:
    ///
    /// - `complete` with a bounded map carrying the runtime-assigned
    ///   `request_id`, the closed `decision` spelling (`approve`, `deny` or
    ///   `cancel`) and the `payload` returned by the frontend or host;
    /// - `fail` with [`LuaHostErrorCode::InteractionCancelled`] when the
    ///   request is revoked by run, plugin activation or instance lifecycle or
    ///   by explicit cancellation;
    /// - `fail` with the structured host error for a rejected or failed
    ///   request.
    ///
    /// Returning `Err` fails the request immediately without suspending the
    /// task and without using `continuation`. The default implementation
    /// reports that interaction requests are absent with
    /// [`LuaHostErrorCode::HostUnavailable`] instead of blocking the realm
    /// owner thread. Runtime wiring overrides this method.
    ///
    /// # Errors
    ///
    /// The host does not support interaction requests, the caller context is
    /// missing, cancelled, foreign or stopped, the request is invalid or the
    /// pending table is full.
    fn request_interaction(
        &self,
        _request: HostInteractionRequest,
        _continuation: HostContinuation,
        _context: &CallContext,
    ) -> Result<(), LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide interaction requests",
        ))
    }

    /// Collects the active prompt sections of the caller's app instance.
    ///
    /// The Lua SDK calls this from `freya.prompt.collect(context?)` on the
    /// realm owner thread. The host must resolve the live caller binding from
    /// `context` (never from the Lua-supplied context value), collect active
    /// committed sections in deterministic order with the bounded `context`
    /// value, and return a bounded map with the versioned
    /// `prompt-section/v1` shape (`protocol`, `total_bytes` and ordered
    /// `sections` entries carrying `id`, `plugin`, `generation`, `priority`
    /// and `text`). The default implementation reports that prompt collection
    /// is absent with [`LuaHostErrorCode::HostUnavailable`].
    ///
    /// # Errors
    ///
    /// The host does not support prompt collection, the caller context is
    /// missing, foreign, stale, stopped or cancelled, or collection was
    /// rejected.
    fn collect_prompt_sections(
        &self,
        _context_value: HostValue,
        _context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide prompt collection",
        ))
    }

    /// Invokes one backend-hook chain of the caller's app instance.
    ///
    /// The Lua SDK calls this from `freya.hooks.invoke(name, mode, payload)`
    /// on the realm owner thread. The host must resolve the live caller binding
    /// from `context`, invoke matching active registrations in deterministic
    /// order and return a bounded map carrying the versioned `backend-hook/v1`
    /// report (`protocol`, `invoked`, `stopped`, `failures` and final
    /// `payload`). The default implementation reports that backend hooks are
    /// absent with [`LuaHostErrorCode::HostUnavailable`].
    ///
    /// # Errors
    ///
    /// The host does not support backend hooks, the caller context is missing,
    /// foreign, stale, stopped or cancelled, or the chain or a callback failed.
    fn invoke_backend_hook(
        &self,
        _name: String,
        _mode: LuaBackendHookMode,
        _payload: HostValue,
        _context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide backend hooks",
        ))
    }

    /// Calls one Lua service resolved in the caller's app instance scope.
    ///
    /// The Lua SDK calls this from `freya.services.call(name, arguments?)` on
    /// the realm owner thread. The host must resolve the live caller binding
    /// from `context`, verify the caller package declared the service
    /// dependency, resolve a live provider activation in the same instance and
    /// call it with a runtime-derived callee context, returning the bounded
    /// service result. The default implementation reports that Lua service
    /// calls are absent with [`LuaHostErrorCode::HostUnavailable`].
    ///
    /// # Errors
    ///
    /// The host does not support Lua service calls, the caller context is
    /// missing, foreign, stale, stopped or cancelled, the dependency is not
    /// declared, the provider is absent or stale, the call would deadlock its
    /// own realm, or the service callback failed.
    fn call_service(
        &self,
        _name: String,
        _arguments: HostValue,
        _context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide Lua service calls",
        ))
    }

    /// Takes the next queued steer input for the active run of this
    /// invocation.
    ///
    /// The host reads the Rust-owned caller identity from `context` to select
    /// the run and returns the next FIFO queued [`HostValue`], or `None` when
    /// the queue is empty. The call is non-blocking: it never waits for input
    /// to arrive, never awaits and never re-enters Lua. The host must validate
    /// that `context` carries the owning app instance, run and plugin
    /// identities and that the run is still active, so input queued for one
    /// run, instance or plugin is never consumed by another. A returned value
    /// must satisfy the realm's [`ValueLimits`](crate::ValueLimits); the realm
    /// validates it again and rejects an oversized value with
    /// `VALUE_LIMIT_EXCEEDED`.
    ///
    /// The default implementation reports that steer input is absent with
    /// [`LuaHostErrorCode::HostUnavailable`] instead of silently returning
    /// an empty queue. Runtime wiring overrides this method.
    ///
    /// # Errors
    ///
    /// The host does not support run input, the caller context is cancelled
    /// or lacks a run identity, the run is unknown, foreign, cancelling,
    /// terminal or owned by a stopped app instance, or the run input is
    /// rejected.
    fn take_run_input(&self, _context: &CallContext) -> Result<Option<HostValue>, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide run input",
        ))
    }

    /// Submits one bounded background job for the caller's live app instance
    /// and plugin activation generation.
    ///
    /// The Lua SDK calls this from `freya.jobs.submit(spec)` on the realm owner
    /// thread after registering the one-shot work callback in the realm
    /// registry. Submission is non-blocking: the host must resolve the live
    /// caller binding from `context` (never from the request fields), enforce
    /// capacity and value bounds, bind the job to the resolved app instance,
    /// plugin identity, activation generation and kernel scope, schedule the
    /// work without running Lua on the calling thread, and return a bounded
    /// receipt map carrying at least `job_id`, `state` and `label`. The
    /// default implementation reports that job services are absent with
    /// [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides this
    /// method.
    ///
    /// # Errors
    ///
    /// The host does not support jobs, the caller binding is missing, foreign,
    /// stale, stopped or cancelled, the label or input is invalid or oversized,
    /// the active job capacity is exhausted, or durable job submission failed.
    fn submit_job(
        &self,
        _request: HostJobRequest,
        _context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide job services",
        ))
    }

    /// Returns the owned record of one job bound to the caller's identity.
    ///
    /// The Lua SDK calls this from `freya.jobs.status(job_id)` on the caller's
    /// realm owner thread. The host resolves the live caller app instance and
    /// plugin activation generation from `context`, rejects unknown, forged,
    /// foreign, stale or revoked job identities, and returns a bounded map
    /// carrying the job protocol version, identity, owning instance, plugin,
    /// generation, label, closed state and the terminal result or failure when
    /// present. The default implementation reports
    /// [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides this
    /// method.
    ///
    /// # Errors
    ///
    /// The host does not support jobs, the caller binding is missing, foreign,
    /// stale, stopped or cancelled, or the job identity is unknown, forged,
    /// foreign, revoked or not owned by the caller.
    fn job_status(&self, _job_id: u64, _context: &CallContext) -> Result<HostValue, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide job services",
        ))
    }

    /// Requests cancellation of one job bound to the caller's identity.
    ///
    /// Returns `true` when the request moved a queued or running job into a
    /// cancelling or cancelled state and `false` when the job was already
    /// cancelling or terminal. Unknown, forged, foreign, stale or revoked job
    /// identities are rejected instead of treated as a no-op. The default
    /// implementation reports [`LuaHostErrorCode::HostUnavailable`]. Runtime
    /// wiring overrides this method.
    ///
    /// # Errors
    ///
    /// The host does not support jobs, the caller binding is missing, foreign,
    /// stale, stopped or cancelled, or the job identity is unknown, forged,
    /// foreign, revoked, cancelling or terminal.
    fn cancel_job(&self, _job_id: u64, _context: &CallContext) -> Result<bool, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide job services",
        ))
    }

    /// Lists bounded job summaries owned by the caller's plugin generation.
    ///
    /// The host resolves the live caller binding from `context` and returns a
    /// bounded array of summary maps carrying the protocol version, identity,
    /// owning instance, plugin, generation, label and closed state for every
    /// retained job of that exact plugin activation generation. The default
    /// implementation reports [`LuaHostErrorCode::HostUnavailable`]. Runtime
    /// wiring overrides this method.
    ///
    /// # Errors
    ///
    /// The host does not support jobs or the caller binding is missing,
    /// foreign, stale or stopped.
    fn list_jobs(&self, _context: &CallContext) -> Result<HostValue, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide job services",
        ))
    }

    /// Waits for one job bound to the caller's identity and settles
    /// `continuation` when it reaches a terminal state or the wait is
    /// cancelled.
    ///
    /// The Lua SDK calls this from a tracked `freya.async` task after the task
    /// recorded its wait; the realm owner thread returns to its command loop,
    /// so other callbacks and realm close remain possible while the job runs.
    /// The host resolves the live caller binding from `context`, rejects
    /// unknown, forged, foreign, stale or revoked job identities immediately,
    /// and settles `continuation` exactly once:
    ///
    /// - `complete` with the bounded terminal job record map for a succeeded or
    ///   failed job;
    /// - `fail` with [`LuaHostErrorCode::JobCancelled`] when the job was
    ///   cancelled or its plugin activation or app instance lifecycle ended;
    /// - `fail` with [`LuaHostErrorCode::Cancelled`] when the caller context was
    ///   cancelled while waiting.
    ///
    /// Returning `Err` fails the wait immediately without suspending the task
    /// and without using `continuation`. The default implementation reports
    /// [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides this
    /// method.
    ///
    /// # Errors
    ///
    /// The host does not support jobs, the caller binding is missing, foreign,
    /// stale, stopped or cancelled, or the job identity is unknown, forged,
    /// foreign, revoked or not owned by the caller.
    fn wait_job(
        &self,
        _job_id: u64,
        _continuation: HostContinuation,
        _context: &CallContext,
    ) -> Result<(), LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide job services",
        ))
    }

    /// Reads one key from the caller's app-private storage namespace.
    ///
    /// The Lua SDK calls this from `freya.storage.app.get(key)` or
    /// `freya.storage.instance.get(key)` on the realm owner thread. The host
    /// resolves the live caller identity, activation generation, kernel scope
    /// and fixed namespace scope from the Rust-owned `context` (never from a
    /// Lua-supplied identity), checks the Host Capability Broker for an exact
    /// host-approved `CapabilityRequest::Storage(scope)` grant, and issues a
    /// host-only storage access only after approval. The caller key is already
    /// bounded UTF-8; the host storage backend validates the key grammar and
    /// confinement. Returning `None` means the key is absent in the caller's
    /// namespace. Stored bytes are opaque and never include paths, roots,
    /// namespace identities or access tokens.
    ///
    /// The default implementation reports that app-private storage is absent
    /// with [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides
    /// this method.
    ///
    /// # Errors
    ///
    /// The host does not support storage, the caller binding is missing,
    /// foreign, stale, stopped or cancelled, the storage capability is
    /// undeclared, denied or revoked, the key is invalid or the backend fails.
    fn storage_read(
        &self,
        _scope: HostStorageScope,
        _key: &str,
        _context: &CallContext,
    ) -> Result<Option<Vec<u8>>, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide app storage",
        ))
    }

    /// Writes one key in the caller's app-private storage namespace.
    ///
    /// The host resolves authority exactly as for
    /// [`Self::storage_read`], validates the bounded value against the
    /// configured backend limits and writes atomically. A rejected capability,
    /// invalid key, path escape or quota failure changes nothing. The host
    /// never exposes a filesystem path, root, namespace identity or access
    /// token to Lua.
    ///
    /// The default implementation reports that app-private storage is absent
    /// with [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides
    /// this method.
    ///
    /// # Errors
    ///
    /// The host does not support storage, the caller binding is missing,
    /// foreign, stale, stopped or cancelled, the storage capability is
    /// undeclared, denied or revoked, the key or value is invalid or
    /// oversized, or the backend fails.
    fn storage_write(
        &self,
        _scope: HostStorageScope,
        _key: &str,
        _value: &[u8],
        _context: &CallContext,
    ) -> Result<(), LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide app storage",
        ))
    }

    /// Deletes one key in the caller's app-private storage namespace.
    ///
    /// The host resolves authority exactly as for
    /// [`Self::storage_read`]. Returns `true` when a stored value was removed
    /// and `false` when the key was absent in the caller's namespace.
    ///
    /// The default implementation reports that app-private storage is absent
    /// with [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides
    /// this method.
    ///
    /// # Errors
    ///
    /// The host does not support storage, the caller binding is missing,
    /// foreign, stale, stopped or cancelled, the storage capability is
    /// undeclared, denied or revoked, the key is invalid or the backend fails.
    fn storage_delete(
        &self,
        _scope: HostStorageScope,
        _key: &str,
        _context: &CallContext,
    ) -> Result<bool, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide app storage",
        ))
    }

    /// Returns whether one exact key exists in the caller's app-private
    /// storage namespace.
    ///
    /// The host resolves authority exactly as for
    /// [`Self::storage_read`]. This bounded existence check does not decode or
    /// return the stored value.
    ///
    /// The default implementation reports that app-private storage is absent
    /// with [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides
    /// this method.
    ///
    /// # Errors
    ///
    /// The host does not support storage, the caller binding is missing,
    /// foreign, stale, stopped or cancelled, the storage capability is
    /// undeclared, denied or revoked, the key is invalid or the backend fails.
    fn storage_exists(
        &self,
        _scope: HostStorageScope,
        _key: &str,
        _context: &CallContext,
    ) -> Result<bool, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide app storage",
        ))
    }

    /// Lists stored keys with an optional literal prefix in the caller's
    /// app-private storage namespace.
    ///
    /// The host resolves authority exactly as for
    /// [`Self::storage_read`], validates that `limit` is between one and the
    /// configured list bound, and returns sorted `{ key, bytes }` entries
    /// without value payloads. Every stored record scanned is validated
    /// fail-closed by the backend before results are returned.
    ///
    /// The default implementation reports that app-private storage is absent
    /// with [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides
    /// this method.
    ///
    /// # Errors
    ///
    /// The host does not support storage, the caller binding is missing,
    /// foreign, stale, stopped or cancelled, the storage capability is
    /// undeclared, denied or revoked, the key prefix or limit is invalid, or
    /// the backend fails.
    fn storage_list(
        &self,
        _scope: HostStorageScope,
        _prefix: Option<&str>,
        _limit: usize,
        _context: &CallContext,
    ) -> Result<Vec<HostStorageEntry>, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide app storage",
        ))
    }

    /// Sends one bounded request for an exact host through the host network
    /// authority and returns the opaque response payload bytes.
    ///
    /// The Lua SDK calls this from `freya.network.request(options)` on the
    /// realm owner thread. The host resolves the live caller identity and
    /// activation subject from the Rust-owned `context` (never from a
    /// Lua-supplied identity), requires a host-approved
    /// `CapabilityRequest::Network(host)` grant for that exact host and asks
    /// the configured backend to issue or reuse a host-only network access.
    /// The host enforces request and response bounds, deadline and cancellation
    /// rules and never returns an access token, transport setting or payload
    /// byte in an error.
    ///
    /// The default implementation reports that network access is absent with
    /// [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides this
    /// method.
    ///
    /// # Errors
    ///
    /// The host does not support network access, the caller binding is
    /// missing, foreign, stale, stopped or cancelled, the exact host
    /// capability is undeclared, denied or revoked, the host or request is
    /// invalid or out of bounds, no transport is available, or the network
    /// backend fails.
    fn network_request(
        &self,
        _request: HostNetworkRequest,
        _context: &CallContext,
    ) -> Result<Vec<u8>, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide network access",
        ))
    }

    /// Runs one bounded host-allowlisted process and returns its captured
    /// output and exit outcome.
    ///
    /// The Lua SDK calls this from `freya.process.run(options)` on the realm
    /// owner thread. The host resolves the live caller identity and activation
    /// subject from the Rust-owned `context` (never from a Lua-supplied
    /// identity), requires a host-approved `CapabilityRequest::Process` grant,
    /// validates the closed request shape, program key, arguments, timeout and
    /// sandbox requirement and asks the configured backend to issue or reuse
    /// an exact program-scoped process access. Executable paths, working
    /// directories, environment values, access tokens and runner settings stay
    /// host-owned and never reach Lua. A request that requires OS sandbox
    /// isolation fails closed unless the backend can enforce it.
    ///
    /// The default implementation reports that process execution is absent
    /// with [`LuaHostErrorCode::HostUnavailable`]. Runtime wiring overrides
    /// this method.
    ///
    /// # Errors
    ///
    /// The host does not support process execution, the caller binding is
    /// missing, foreign, stale, stopped or cancelled, the process capability
    /// is undeclared, denied or revoked, the program, arguments, timeout or
    /// sandbox requirement is invalid or out of bounds, the program is not
    /// allowlisted, the output exceeds its quota, no OS sandbox is available
    /// or the process backend fails.
    fn process_run(
        &self,
        _request: HostProcessRequest,
        _context: &CallContext,
    ) -> Result<HostProcessOutput, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "this host dispatcher does not provide process execution",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_context_carries_caller_identity_and_cancellation() {
        let cancellation = Cancellation::new();
        let context = CallContext::new()
            .with_app("app")
            .with_instance("instance")
            .with_run("run")
            .with_plugin("plugin")
            .with_activation_generation("generation:7")
            .with_cancellation(cancellation.clone());
        assert_eq!(context.app_id(), Some("app"));
        assert_eq!(context.instance_id(), Some("instance"));
        assert_eq!(context.run_id(), Some("run"));
        assert_eq!(context.plugin_id(), Some("plugin"));
        assert_eq!(context.activation_generation(), Some("generation:7"));
        assert!(context.delegated_principal().is_none());
        assert!(!context.is_cancelled());
        cancellation.cancel();
        assert!(context.is_cancelled());
    }

    #[test]
    fn a_delegated_principal_is_distinct_from_the_executing_activation() {
        let principal = CallPrincipal::new(
            "app",
            "instance",
            "caller.plugin",
            "generation:3",
            "scope:9",
        );
        let context = CallContext::new()
            .with_app("app")
            .with_instance("instance")
            .with_plugin("provider.plugin")
            .with_activation_generation("generation:4")
            .with_delegated_principal(principal.clone());
        assert_eq!(context.plugin_id(), Some("provider.plugin"));
        assert_eq!(context.activation_generation(), Some("generation:4"));
        let carried = match context.delegated_principal() {
            Some(carried) => carried,
            None => panic!("the delegated principal must be carried"),
        };
        assert_eq!(carried, &principal);
        assert_eq!(carried.app_id(), "app");
        assert_eq!(carried.instance_id(), "instance");
        assert_eq!(carried.plugin_id(), "caller.plugin");
        assert_eq!(carried.generation(), "generation:3");
        assert_eq!(carried.scope_id(), "scope:9");
    }
}
