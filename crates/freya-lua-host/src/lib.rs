//! The Lua 5.4 execution engine and the only bridge between Rust authority and
//! Lua application behaviour.
//!
//! This crate owns Realm supervision, entry loading, bounded value
//! conversion, the asynchronous realm command queue, the minimal Lua SDK and
//! the host capability seam. It has no kernel, runtime, purr-kit or frontend
//! dependency; a higher layer maps collected Lua registrations into kernel
//! plugins, services, events and tools.
//!
//! The implemented slice is deliberately narrow:
//!
//! - Lua 5.4 realms on a dedicated owner thread with a bounded command queue
//!   and notification-based completion, running under an explicit
//!   [`RealmTrustMode`];
//! - [`RealmTrustMode::AppManaged`] is the default: an explicit
//!   standard-library whitelist limited to `table`, `string`, `math` and
//!   `utf8`, with the ambient `dofile`, `loadfile`, `load`,
//!   `collectgarbage`, `print` and `coroutine` doors removed, `package`,
//!   `io`, `os` and `debug` unloaded, and a host-provided immutable `require`
//!   that loads only package-local UTF-8 `.lua` modules from a canonical
//!   package module root with bounded source size, cycle detection and a
//!   per-realm cache; an explicit Rust-host [`RealmTrustMode::HostTrusted`]
//!   opt-in loads the complete safe standard library (host-equivalent trust,
//!   not capability-confined) with ambient filesystem `require`; both modes
//!   keep the global instruction hook across Lua threads and a memory limit;
//!   [`RealmTrustMode::WorkerSandboxed`] fails closed with `INVALID_CONFIG`;
//! - tracked `freya.async` tasks, cancellation, host timer continuations and
//!   bounded streams with backpressure under the shared realm budget;
//! - [`HostValue`] conversion that rejects cycles, mixed or sparse tables,
//!   non-finite numbers, functions and userdata, and enforces per-container
//!   depth, item and string bounds plus whole-value total value and string
//!   budgets so shared acyclic Lua tables and strings cannot expand without
//!   bound;
//! - [`RealmHandle::load`], which evaluates an entry source and returns the raw
//!   callback registrations without interpreting them as kernel plugins;
//! - host-controlled package-local `require` for App Managed realms, bounded
//!   by a canonical package module root, `RealmLimits::max_module_bytes`, the
//!   existing instruction and memory budgets, cycle detection and a per-realm
//!   cache that is cleared by failed entry loads and realm close;
//! - `freya.context.register_service`, `freya.services.call`,
//!   `freya.events.on`, `freya.events.subscribe`, awaitable
//!   `freya.events.emit`, `freya.prompt.register`, `freya.prompt.collect`,
//!   `freya.hooks.register`, `freya.hooks.invoke`, `freya.tools.register`,
//!   `freya.tools.invoke`, `freya.llm.generate` and `freya.app.command`,
//!   dispatched through the injected [`HostDispatcher`];
//! - `freya.log.debug`, `freya.log.info`, `freya.log.warn` and
//!   `freya.log.error`, validating bounded messages and field maps and
//!   dispatching structured [`HostLogRecord`] diagnostics with the
//!   Rust-owned [`CallContext`] through [`HostDispatcher::log`];
//! - `freya.json.encode` and `freya.json.decode`, enforcing [`ValueLimits`]
//!   over strict `serde_json` serialization and an iterative parser that
//!   rejects duplicate object keys;
//! - `freya.ui.view`, `freya.ui.action` and `freya.ui.invalidate` staging
//!   view/action descriptors and invalidating through the host seam, with
//!   typed [`RealmHandle::render_view`] and [`RealmHandle::invoke_ui_action`]
//!   callbacks, plus immutable `freya.ui.asset(name)` host-resolved local UI
//!   asset lookup through [`HostDispatcher::resolve_ui_asset`];
//! - `freya.run.id` reading the Rust-owned [`CallContext`] run identity and
//!   `freya.run.take_input` draining the next queued steer input through
//!   [`HostDispatcher::take_run_input`] without blocking the realm thread;
//! - the immutable bounded `freya.jobs` module with synchronous `submit`,
//!   `status`, `cancel` and `list` calls and an awaitable `wait` that suspend
//!   through the host [`HostContinuation`] seam, with the work callback held in
//!   the owning realm registry and released when the job settles;
//! - the immutable `freya.storage` module with `freya.storage.app` and
//!   `freya.storage.instance` scope tables exposing `get`, `set`, `delete`,
//!   `exists` and `list` over raw string bytes and bounded closed options,
//!   dispatching through [`HostDispatcher`] storage operations with the
//!   Rust-owned [`CallContext`] and no Lua-visible path, root, namespace or
//!   access token;
//! - the immutable `freya.network` module with one closed bounded `request`
//!   operation over an exact lowercase host, binary-safe payload and optional
//!   millisecond timeout, returning raw response bytes through
//!   [`HostDispatcher::network_request`] with no Lua-visible grant, access
//!   token, scheme, port, path, transport or endpoint;
//! - the immutable `freya.process` module with one closed bounded `run`
//!   operation over a host-policy program key, literal bounded arguments,
//!   optional millisecond timeout and closed sandbox requirement, returning
//!   `{ success, exit_code, stdout, stderr }` through
//!   [`HostDispatcher::process_run`] with no Lua-visible executable path,
//!   environment, working directory, grant or access token;
//! - the immutable `freya.approval` module with one awaitable
//!   `freya.approval.request` operation over [`HostDispatcher::request_interaction`]
//!   and the host continuation seam;
//! - `freya.async.spawn`, task `join` / `cancel` / `status`,
//!   `freya.async.sleep` through [`HostDispatcher::schedule_timer`] and
//!   [`HostContinuation`], and bounded `freya.async.stream` handles with
//!   backpressure. Runtime host timer/future wiring and host-fed streams are
//!   later milestones.

mod approval_sdk;
mod async_sdk;
mod bridge;
mod cancel;
mod continuation;
mod error;
mod events_sdk;
mod hooks_sdk;
mod host;
mod jobs_sdk;
mod json_sdk;
mod log_sdk;
mod module;
mod network_sdk;
mod package;
mod process_sdk;
mod prompt_sdk;
mod realm;
mod registration;
mod run_sdk;
mod sdk;
mod services_sdk;
mod storage_sdk;
mod stream;
mod task;
mod trust;
mod value;

pub use bridge::{
    CallContext, CallPrincipal, HostDispatcher, HostEventEmission, HostInteractionRequest,
    HostJobRequest, HostLlmRequest, HostLlmResponse, HostLogLevel, HostLogRecord,
    HostNetworkRequest, HostProcessOutput, HostProcessRequest, HostProcessSandbox,
    HostStorageEntry, HostStorageScope, HostToolCall, MAX_NETWORK_HOST_BYTES,
    MAX_NETWORK_PAYLOAD_BYTES, MAX_NETWORK_RESPONSE_BYTES, MAX_NETWORK_TIMEOUT_MS,
    MAX_PROCESS_ARGUMENTS, MAX_PROCESS_ARGUMENT_BYTES, MAX_PROCESS_PROGRAM_BYTES,
    MAX_PROCESS_STDERR_BYTES, MAX_PROCESS_STDOUT_BYTES, MAX_PROCESS_TIMEOUT_MS,
    MAX_STORAGE_KEY_BYTES, MAX_STORAGE_LIST_ENTRIES, MAX_STORAGE_PREFIX_BYTES,
    MAX_STORAGE_VALUE_BYTES,
};
pub use cancel::{Cancellation, CancellationWait};
pub use continuation::HostContinuation;
pub use error::{LuaHostError, LuaHostErrorCode};
pub use host::LuaHost;
pub use package::{validate_lua_source, PackageSource};
pub use realm::{RealmFuture, RealmHandle, RealmLimits};
pub use registration::{
    CallbackId, LuaBackendHookMode, LuaBackendHookRegistration, LuaCallbackRegistration,
    LuaEventMode, LuaEventRegistration, LuaEventScope, LuaPromptSectionRegistration,
    LuaRegistrations, LuaToolRegistration, LuaUiActionRegistration, LuaViewRegistration,
    MAX_REGISTRATIONS_PER_LOAD, MAX_REGISTRATION_PRIORITY,
};
pub use trust::RealmTrustMode;
pub use value::{HostValue, ValueLimits};
