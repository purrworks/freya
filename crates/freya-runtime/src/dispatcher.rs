//! The runtime implementation of the Lua host capability seam.
//!
//! `generate` hands the provider future to the runtime's Tokio host executor
//! and waits on a oneshot result on the calling realm thread. The realm thread
//! parks until either the host result arrives or the caller cancels; it never
//! polls the provider future itself, so a `reqwest`/`hyper` future always runs
//! with an ambient Tokio reactor. When the caller context names an active
//! `Running` run owned by that app instance (by the caller plugin or by the
//! app package while an active app-private plugin serves it), the host future drives
//! purr-kit provider streaming (`Provider::generate_stream`), forwards each
//! provider event as bounded transient `StreamChunk` events on that run's
//! event stream with the closed
//! [`ModelStreamLabel`](crate::ModelStreamLabel) vocabulary, and still
//! assembles the final response through `Stream::result` so Lua receives the
//! same [`HostLlmResponse`] shape as a non-streaming call. Cancellation of the
//! caller context or the target run stops forwarding promptly, closes the
//! provider stream and returns `CANCELLED`; chunks that race with run
//! termination are rejected by the run event path and ignored. A provider
//! whose `generate_stream` reports `Unsupported` before a stream opens falls
//! back to non-streaming `Provider::generate` with no chunks emitted. Calls
//! outside an active run keep the non-streaming path.
//!
//! `invoke_tool` routes through the runtime's guarded tool dispatcher (live
//! caller subject resolution, `CapabilityRequest::ToolCall` broker grant check,
//! active source-listed tool lookup, closed input-schema validation and an
//! empty purr-kit `CapSet`) and runs its purr-kit future on the calling realm
//! thread. That is deliberate: Lua tools call back into their own realm, and a
//! realm command enqueued from another executor worker would wait behind the
//! owner thread that is already waiting for the tool. The tool future therefore
//! blocks only the realm that dispatched it, never a host executor worker.
//! Callers outside a realm use the genuinely asynchronous
//! [`RuntimeHandle::invoke_tool`].
//!
//! `invalidate_ui` resolves the live app instance from the caller's
//! [`CallContext`], verifies that the calling plugin owns the view, marks the
//! view dirty and wakes the instance's asynchronous render task with a
//! coalescing notification. It never waits for the re-render on the realm
//! owner thread, so a view callback or action may invalidate its own view
//! without deadlocking against the realm queue. `resolve_ui_asset` resolves
//! the caller's live capability subject, requires a host-approved
//! `CapabilityRequest::LocalAsset` grant and returns the opaque handle for one
//! host-registered asset of the exact live activation, or `None` when the
//! name is not registered there. `take_run_input` dequeues the
//! next steer input from the active run named by the caller's [`CallContext`]
//! through the runtime's ownership-checked run input queue; it is a short
//! synchronous lock-and-pop and never awaits on the realm owner thread.
//! `request_interaction` validates the caller binding and request bounds,
//! registers one pending `interaction/v1` request in the app instance's
//! coordinator and schedules a host-executor task that awaits its single
//! resolution or lifecycle revocation and settles the tracked Lua task
//! continuation once. It never blocks the realm owner thread: the Lua task
//! yields through the `freya.async` continuation bridge and the owner thread
//! keeps serving commands until the decision or cancellation wakes it. A
//! context cancellation drops the interaction handle, revoking the pending
//! request before the waiter fails with `CANCELLED`.
//! `network_request` resolves the live caller subject, validates the exact
//! host and `CapabilityRequest::Network(host)` broker grant, issues or reuses
//! a host-scoped network access and drives the asynchronous backend `send`
//! future on the Tokio host executor while the realm thread parks with
//! cancellation observation. No authority, broker or backend lock is held
//! across the await. `process_run` resolves the live caller, validates the
//! closed request shape, program, arguments, timeout and sandbox requirement
//! and `CapabilityRequest::Process` grant, issues or reuses an exact
//! program-scoped process access and runs the synchronous blocking backend
//! `run` call on the host executor's blocking pool so the realm owner thread
//! never executes host I/O or a child process itself; cancellation and
//! revocation cancel the kernel cancellation token passed to the backend and
//! wake the waiting realm thread. Adapter failures map to structured
//! `NETWORK_*`/`PROCESS_*` diagnostics without forwarding backend messages,
//! paths, environment values, payload bytes or process output.
//! `schedule_timer` keeps the trait default and reports `HOST_UNAVAILABLE`;
//! runtime timers or host futures for `freya.async.sleep` are a later
//! milestone. `log` resolves the live caller binding from the Rust-owned
//! [`CallContext`], revalidates the bounded message and field map against the
//! runtime [`ValueLimits`], and appends one owned [`HostLogRecord`] to the
//! runtime-wide bounded in-memory log sink without blocking the realm owner
//! thread, re-entering Lua or touching the durable EventLog. A full sink
//! rejects the new record with `QUEUE_FULL` instead of evicting an accepted
//! record; missing, foreign, stopped or inactive callers fail closed with a
//! structured `LOG_REJECTED` host failure, and caller cancellation keeps
//! `CANCELLED`.
//!
//! [`RuntimeHandle::invoke_tool`]: crate::RuntimeHandle::invoke_tool

use std::future::Future;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use freya_capabilities::storage::{StorageAccess, StorageBackend, StorageEntry, StorageError};
use freya_capabilities::{
    NetworkError, NetworkErrorCode, NetworkHost as BackendNetworkHost, NetworkRequest,
    ProcessError, ProcessErrorCode, ProcessRequest, ProcessSandbox,
};
use freya_kernel::{
    Cancellation as KernelCancellation, EventKey, KernelName, PluginId, ServiceKey,
};
use freya_lua_host::{
    CallContext, Cancellation, HostContinuation, HostDispatcher, HostEventEmission,
    HostInteractionRequest, HostJobRequest, HostLlmRequest, HostLlmResponse, HostLogRecord,
    HostNetworkRequest, HostProcessOutput, HostProcessRequest, HostProcessSandbox,
    HostStorageEntry, HostStorageScope, HostToolCall, HostValue, LuaBackendHookMode, LuaEventMode,
    LuaEventScope, LuaHostError, LuaHostErrorCode, ValueLimits, MAX_NETWORK_PAYLOAD_BYTES,
    MAX_NETWORK_RESPONSE_BYTES, MAX_NETWORK_TIMEOUT_MS, MAX_PROCESS_ARGUMENTS,
    MAX_PROCESS_ARGUMENT_BYTES, MAX_PROCESS_STDERR_BYTES, MAX_PROCESS_STDOUT_BYTES,
    MAX_PROCESS_TIMEOUT_MS, MAX_STORAGE_KEY_BYTES, MAX_STORAGE_LIST_ENTRIES,
    MAX_STORAGE_PREFIX_BYTES, MAX_STORAGE_VALUE_BYTES,
};
use purr_kit::inference::{GenerateResponse, ModelRef, ModelRequest, Provider, StreamEvent};
use purr_kit::message::{Message, Part};
use purr_kit::ErrorKind;
use tokio::sync::oneshot;

use crate::capability::{CapabilityRequest, CapabilitySubject, NetworkHost, StorageScope};
use crate::durable::{
    append_tool_call, append_tool_result, tool_failure_payload, tool_success_payload,
};
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::extensions::{
    self, BackendHookMode, BackendHookRequest, PromptSectionRequest, BACKEND_HOOK_PROTOCOL_VERSION,
    PROMPT_SECTION_PROTOCOL_VERSION,
};
use crate::identity::RunId;
use crate::interaction::{InteractionKind, InteractionPrompt, InteractionResolution};
use crate::jobs::{
    job_receipt_value, job_record_value, job_summaries_value, wait_for_outcome, JobId, JobWaitStart,
};
use crate::log::{validate_log_fields, validate_log_message};
use crate::lua::LuaService;
use crate::model_stream::{finish_name, stream_event_chunks};
use crate::network::network_runtime_error;
use crate::process::process_runtime_error;
use crate::run_protocol::{RunEventKind, RunInput};
use crate::runtime::{service_callee_context, AppInstance, ModelStreamRun, RuntimeState};
use crate::storage::storage_runtime_error;
use crate::tool::{
    call_registered, content_to_value, execution_failure_payload, lua_execution_error,
    lua_guard_error, prepare_tool_call, GuardFailure,
};
use crate::ui::MAX_UI_ASSET_NAME_BYTES;

/// One runtime capability dispatcher shared by every Lua realm.
///
/// A realm thread outlives the `RuntimeHandle` that created it until its
/// owning realm is dropped, so it must not keep the runtime state alive. The
/// dispatcher holds a weak reference and upgrades it per call: a call that
/// arrives after the runtime dropped reports `HOST_UNAVAILABLE` instead of
/// resurrecting the runtime or leaking its executor and realm threads.
pub(crate) struct RuntimeDispatcher {
    pub(crate) state: Weak<RuntimeState>,
}

impl RuntimeDispatcher {
    fn state(&self) -> Result<Arc<RuntimeState>, LuaHostError> {
        self.state.upgrade().ok_or_else(|| {
            LuaHostError::new(
                LuaHostErrorCode::HostUnavailable,
                "the runtime that owns this Lua realm has been dropped",
            )
        })
    }
}

impl HostDispatcher for RuntimeDispatcher {
    fn generate(
        &self,
        request: HostLlmRequest,
        context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        let state = self.state()?;
        let instance: Arc<AppInstance> = state.running_instance(context)?;
        if context.is_cancelled() {
            return Err(cancelled("the model call was cancelled before dispatch"));
        }

        let model = request.model.ok_or_else(|| {
            LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                "the model reference is required",
            )
        })?;
        let model = ModelRef::new(model).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!("the requested model reference is invalid: {error}"),
            )
        })?;
        let mut messages = Vec::new();
        if let Some(system) = request.system {
            messages.push(Message::system(system));
        }
        messages.push(Message::user(request.prompt));
        let model_request = ModelRequest {
            messages: messages.into(),
            max_output_tokens: request.max_output_tokens,
            ..ModelRequest::default()
        };

        let response = match state.model_stream_run(context, &instance) {
            Some(run) => stream_model_response(&state, context, &model, model_request, run)?,
            None => generate_whole_response(&state, context, &model, model_request)?,
        };
        if context.is_cancelled() {
            return Err(cancelled("the model result arrived after cancellation"));
        }
        if instance.is_stopped() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the app instance stopped while the model call was running",
            ));
        }
        host_llm_response(&state, response)
    }

    fn invoke_tool(
        &self,
        name: &str,
        arguments: &HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        let state = self.state()?;
        let _live = state.running_instance(context)?;
        if context.is_cancelled() {
            return Err(cancelled("the tool call was cancelled before dispatch"));
        }
        let (instance, subject) = state
            .resolve_caller_subject(context)
            .map_err(|error| lua_guard_error(GuardFailure::Capability(error)))?;
        let prepared = prepare_tool_call(&state, &instance, &subject, name, arguments)
            .map_err(lua_guard_error)?;
        if context.is_cancelled() {
            return Err(cancelled("the tool call was cancelled before dispatch"));
        }
        // Only an authorized, schema-validated, active and non-reentrant call
        // reaches this point; record the durable call fact before execution
        // begins and refuse to execute when it cannot be persisted.
        let executing_plugin = context
            .plugin_id()
            .map(|plugin| PluginId::from_string(plugin.to_owned()))
            .unwrap_or_else(|| subject.plugin_id().clone());
        let _blocked = match prepared.owner_plugin.as_ref() {
            Some(owner) => Some(
                instance
                    .try_block_realm(&executing_plugin, std::slice::from_ref(owner))
                    .map_err(|blocked| {
                        LuaHostError::new(
                            LuaHostErrorCode::ToolDenied,
                            format!(
                                "tool `{name}` belongs to blocked realm {blocked} and cannot be called synchronously"
                            ),
                        )
                    })?,
            ),
            None => None,
        };
        let call_id = append_tool_call(
            &state.event_log,
            &instance.id,
            context.run_id(),
            name,
            arguments.clone(),
        )
        .map_err(|error| tool_persistence_error(error, "tool call"))?;
        let outcome = block_on_cancellable(call_registered(&prepared), context.cancellation());
        let payload = match &outcome {
            Ok(Ok(content)) => tool_success_payload(content_to_value(content, &state.value_limits)),
            Ok(Err(error)) => execution_failure_payload(error),
            Err(error) => tool_failure_payload(error.code().as_str(), error.message()),
        };
        append_tool_result(
            &state.event_log,
            &instance.id,
            context.run_id(),
            &call_id,
            payload,
        )
        .map_err(|error| tool_persistence_error(error, "tool result"))?;
        let content = match outcome {
            Ok(Ok(content)) => content,
            Ok(Err(error)) => return Err(lua_execution_error(&instance, context, error)),
            Err(error) => return Err(error),
        };
        if context.is_cancelled() {
            return Err(cancelled("the tool result arrived after cancellation"));
        }
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the app instance stopped while the tool call was running",
            ));
        }
        Ok(content_to_value(&content, &state.value_limits))
    }

    fn invalidate_ui(&self, view_id: &str, context: &CallContext) -> Result<(), LuaHostError> {
        let state = self.state()?;
        let instance: Arc<AppInstance> = state.running_instance(context)?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the UI invalidation was cancelled before dispatch",
            ));
        }
        if view_id.is_empty() || view_id.len() > 128 {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RegistrationInvalid,
                "the view id must contain between one and 128 bytes",
            ));
        }
        let plugin_id = context.plugin_id().ok_or_else(|| {
            LuaHostError::new(
                LuaHostErrorCode::HostUnavailable,
                "a UI invalidation requires a plugin identity",
            )
        })?;
        if instance.is_stopped() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the app instance has stopped",
            ));
        }
        instance.ui.mark_dirty_from_lua(view_id, plugin_id)?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the UI invalidation was cancelled after dispatch",
            ));
        }
        Ok(())
    }

    fn resolve_ui_asset(
        &self,
        name: &str,
        context: &CallContext,
    ) -> Result<Option<String>, LuaHostError> {
        let state = self.state()?;
        let (instance, subject) = state
            .resolve_caller_subject(context)
            .map_err(ui_asset_rejected)?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the UI asset lookup was cancelled before dispatch",
            ));
        }
        if name.is_empty() || name.len() > MAX_UI_ASSET_NAME_BYTES {
            return Err(ui_asset_rejected(RuntimeError::new(
                RuntimeErrorCode::UiAssetInvalid,
                format!(
                    "a UI asset name must contain between one and {MAX_UI_ASSET_NAME_BYTES} bytes"
                ),
            )));
        }
        state
            .capabilities
            .check(&subject, &CapabilityRequest::LocalAsset)
            .map_err(ui_asset_capability_rejected)?;
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the app instance has stopped",
            ));
        }
        let handle = instance.ui.assets().resolve_name(
            &instance.id,
            subject.scope_id(),
            subject.plugin_id(),
            subject.generation(),
            name,
        );
        if context.is_cancelled() {
            return Err(cancelled(
                "the UI asset lookup was cancelled after dispatch",
            ));
        }
        Ok(handle)
    }

    fn log(&self, record: &HostLogRecord, context: &CallContext) -> Result<(), LuaHostError> {
        let state = self.state()?;
        if context.is_cancelled() {
            return Err(cancelled("the log call was cancelled before dispatch"));
        }
        let caller = state.resolve_log_caller(context).map_err(log_error)?;
        validate_log_message(&record.message, &state.value_limits)?;
        validate_log_fields(&record.fields, &state.value_limits)?;
        if context.is_cancelled() {
            return Err(cancelled("the log call was cancelled before recording"));
        }
        state
            .logs
            .push(
                record.level,
                record.message.clone(),
                record.fields.clone(),
                caller,
            )
            .map_err(log_error)?;
        if context.is_cancelled() {
            return Err(cancelled("the log call finished after cancellation"));
        }
        Ok(())
    }

    fn request_interaction(
        &self,
        request: HostInteractionRequest,
        continuation: HostContinuation,
        context: &CallContext,
    ) -> Result<(), LuaHostError> {
        let state = self.state()?;
        let _live = state.running_instance(context)?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the approval request was cancelled before dispatch",
            ));
        }
        let prompt = interaction_prompt(request)?;
        let handle = state
            .open_interaction(context, prompt)
            .map_err(interaction_error)?;
        let cancellation = context.cancellation().clone();
        let task = async move {
            let outcome = tokio::select! {
                biased;
                () = cancellation.cancelled() => None,
                result = handle.wait() => Some(result),
            };
            match outcome {
                None => {
                    let _settled = continuation.fail(cancelled(
                        "the approval request was cancelled before a decision",
                    ));
                }
                Some(Ok(resolution)) => {
                    let _settled = continuation.complete(interaction_resolution_value(&resolution));
                }
                Some(Err(error)) => {
                    let _settled = continuation.fail(interaction_error(error));
                }
            }
        };
        let _receiver = state.host.spawn(task)?;
        Ok(())
    }

    fn submit_job(
        &self,
        request: HostJobRequest,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        let state = self.state()?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the job submission was cancelled before dispatch",
            ));
        }
        let receipt = state.submit_lua_job(context, request).map_err(job_error)?;
        Ok(job_receipt_value(&receipt))
    }

    fn job_status(&self, job_id: u64, context: &CallContext) -> Result<HostValue, LuaHostError> {
        let state = self.state()?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the job status query was cancelled before dispatch",
            ));
        }
        let job_id = job_id_from_u64(job_id)?;
        let (instance, plugin, generation, _runtime) =
            state.resolve_job_caller(context).map_err(job_error)?;
        let record = instance
            .jobs
            .record_for_binding(&plugin, generation, job_id)
            .map_err(job_error)?;
        Ok(job_record_value(&record))
    }

    fn cancel_job(&self, job_id: u64, context: &CallContext) -> Result<bool, LuaHostError> {
        let state = self.state()?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the job cancellation was cancelled before dispatch",
            ));
        }
        let job_id = job_id_from_u64(job_id)?;
        let (instance, plugin, generation, _runtime) =
            state.resolve_job_caller(context).map_err(job_error)?;
        instance
            .jobs
            .cancel_for_binding(
                &plugin,
                generation,
                job_id,
                "the job was cancelled by its owner",
            )
            .map_err(job_error)
    }

    fn list_jobs(&self, context: &CallContext) -> Result<HostValue, LuaHostError> {
        let state = self.state()?;
        if context.is_cancelled() {
            return Err(cancelled("the job listing was cancelled before dispatch"));
        }
        let (instance, plugin, generation, _runtime) =
            state.resolve_job_caller(context).map_err(job_error)?;
        let summaries = instance
            .jobs
            .list_for_binding(&plugin, generation)
            .map_err(job_error)?;
        Ok(job_summaries_value(&summaries))
    }

    fn wait_job(
        &self,
        job_id: u64,
        continuation: HostContinuation,
        context: &CallContext,
    ) -> Result<(), LuaHostError> {
        let state = self.state()?;
        if context.is_cancelled() {
            return Err(cancelled("the job wait was cancelled before dispatch"));
        }
        let job_id = job_id_from_u64(job_id)?;
        let (instance, plugin, generation, _runtime) =
            state.resolve_job_caller(context).map_err(job_error)?;
        let start = instance
            .jobs
            .subscribe_for_binding(&plugin, generation, job_id)
            .map_err(job_error)?;
        match start {
            JobWaitStart::Settled(record) => {
                let _settled = continuation.complete(job_record_value(&record));
                Ok(())
            }
            JobWaitStart::Cancelled(error) => {
                let _settled = continuation.fail(job_error(error));
                Ok(())
            }
            JobWaitStart::Waiting(receiver) => {
                let cancellation = context.cancellation().clone();
                let task = async move {
                    let outcome = tokio::select! {
                        biased;
                        () = cancellation.cancelled() => None,
                        result = wait_for_outcome(receiver) => Some(result),
                    };
                    match outcome {
                        None => {
                            let _settled = continuation.fail(cancelled(
                                "the job wait was cancelled before the job settled",
                            ));
                        }
                        Some(Ok(record)) => {
                            let _settled = continuation.complete(job_record_value(&record));
                        }
                        Some(Err(error)) => {
                            let _settled = continuation.fail(job_error(error));
                        }
                    }
                };
                let _receiver = state.host.spawn(task)?;
                Ok(())
            }
        }
    }

    fn collect_prompt_sections(
        &self,
        context_value: HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        let state = self.state()?;
        let binding = state.resolve_caller_binding(context).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ExtensionRejected,
                format!("the prompt collection caller is not live: {error}"),
            )
        })?;
        let instance = binding.instance;
        let executing_plugin = binding.plugin;
        if context.is_cancelled() {
            return Err(cancelled(
                "the prompt collection was cancelled before dispatch",
            ));
        }
        let mut targets = Vec::new();
        for (plugin_id, runtime) in instance.active_package_runtimes() {
            if runtime.prompt_section_registrations().is_empty() {
                continue;
            }
            if plugin_id == executing_plugin {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ExtensionRejected,
                    format!(
                        "prompt section collection would deadlock against the caller realm {plugin_id}"
                    ),
                ));
            }
            targets.push(plugin_id);
        }
        let limits = state.value_limits;
        let request = PromptSectionRequest::new(context_value)
            .with_cancellation(context.cancellation().clone());
        let _blocked = instance
            .try_block_realm(&executing_plugin, &targets)
            .map_err(|blocked| {
                LuaHostError::new(
                    LuaHostErrorCode::ExtensionRejected,
                    format!("prompt collection would deadlock against blocked realm {blocked}"),
                )
            })?;
        let instance_for_task = Arc::clone(&instance);
        let receiver = state.host.spawn(async move {
            extensions::collect_prompt_sections(&instance_for_task, request, &limits).await
        })?;
        let collection = block_on_cancellable(host_result(receiver), context.cancellation())??
            .map_err(extension_error)?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the prompt collection finished after cancellation",
            ));
        }
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the app instance stopped while prompt sections were collected",
            ));
        }
        let sections = collection
            .sections()
            .iter()
            .map(|section| {
                HostValue::map([
                    ("id".to_owned(), HostValue::String(section.id().to_owned())),
                    (
                        "plugin".to_owned(),
                        HostValue::String(section.plugin_id().as_str().to_owned()),
                    ),
                    (
                        "generation".to_owned(),
                        HostValue::String(section.generation().to_string()),
                    ),
                    (
                        "priority".to_owned(),
                        HostValue::Integer(section.priority()),
                    ),
                    (
                        "text".to_owned(),
                        HostValue::String(section.text().to_owned()),
                    ),
                ])
            })
            .collect();
        let total_bytes = i64::try_from(collection.total_bytes()).unwrap_or(i64::MAX);
        Ok(HostValue::map([
            (
                "protocol".to_owned(),
                HostValue::String(PROMPT_SECTION_PROTOCOL_VERSION.to_owned()),
            ),
            ("total_bytes".to_owned(), HostValue::Integer(total_bytes)),
            ("sections".to_owned(), HostValue::Array(sections)),
        ]))
    }

    fn invoke_backend_hook(
        &self,
        name: String,
        mode: LuaBackendHookMode,
        payload: HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        let state = self.state()?;
        let binding = state.resolve_caller_binding(context).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ExtensionRejected,
                format!("the backend hook caller is not live: {error}"),
            )
        })?;
        let instance = binding.instance;
        let executing_plugin = binding.plugin;
        if context.is_cancelled() {
            return Err(cancelled(
                "the backend hook invocation was cancelled before dispatch",
            ));
        }
        let mut targets = Vec::new();
        for (plugin_id, runtime) in instance.active_package_runtimes() {
            if runtime.backend_hook_registrations(&name, mode).is_empty() {
                continue;
            }
            if plugin_id == executing_plugin {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ExtensionRejected,
                    format!(
                        "the backend hook `{name}` would deadlock against the caller realm {plugin_id}"
                    ),
                ));
            }
            targets.push(plugin_id);
        }
        let limits = state.value_limits;
        let mode = backend_hook_mode(mode);
        let _blocked = instance
            .try_block_realm(&executing_plugin, &targets)
            .map_err(|blocked| {
                LuaHostError::new(
                    LuaHostErrorCode::ExtensionRejected,
                    format!(
                        "the backend hook `{name}` would deadlock against blocked realm {blocked}"
                    ),
                )
            })?;
        let request = BackendHookRequest::new(name, mode, payload)
            .with_cancellation(context.cancellation().clone());
        let instance_for_task = Arc::clone(&instance);
        let receiver = state.host.spawn(async move {
            extensions::invoke_backend_hook(&instance_for_task, request, &limits).await
        })?;
        let report = block_on_cancellable(host_result(receiver), context.cancellation())??
            .map_err(extension_error)?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the backend hook invocation finished after cancellation",
            ));
        }
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the app instance stopped while a backend hook ran",
            ));
        }
        let failures = report
            .failures()
            .iter()
            .map(|failure| {
                HostValue::String(bounded_text(
                    &failure.to_string(),
                    MAX_HOOK_FAILURE_MESSAGE_BYTES,
                ))
            })
            .collect();
        let invoked = i64::try_from(report.invoked()).unwrap_or(i64::MAX);
        Ok(HostValue::map([
            (
                "protocol".to_owned(),
                HostValue::String(BACKEND_HOOK_PROTOCOL_VERSION.to_owned()),
            ),
            ("invoked".to_owned(), HostValue::Integer(invoked)),
            ("stopped".to_owned(), HostValue::Bool(report.stopped())),
            ("failures".to_owned(), HostValue::Array(failures)),
            ("payload".to_owned(), report.into_payload()),
        ]))
    }

    fn call_service(
        &self,
        name: String,
        arguments: HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        let state = self.state()?;
        let binding = state.resolve_caller_binding(context).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ServiceRejected,
                format!("the service caller is not live: {error}"),
            )
        })?;
        let instance = binding.instance;
        let executing_plugin = binding.plugin;
        let subject = binding.subject;
        if context.is_cancelled() {
            return Err(cancelled("the service call was cancelled before dispatch"));
        }
        if name.is_empty() || name.len() > 128 {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ServiceRejected,
                "the service name must contain between one and 128 bytes",
            ));
        }
        let argument_bytes = extensions::validate_host_value(&arguments, &state.value_limits, 0)
            .map_err(|message| {
                LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!("the service arguments are invalid: {message}"),
                )
            })?;
        if argument_bytes > MAX_SERVICE_ARGUMENT_BYTES {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                format!("the service arguments must not exceed {MAX_SERVICE_ARGUMENT_BYTES} bytes"),
            ));
        }
        let caller = instance.package_factory(&executing_plugin).ok_or_else(|| {
            LuaHostError::new(
                LuaHostErrorCode::ServiceRejected,
                format!(
                    "the caller plugin {} is not mounted in app instance {}",
                    executing_plugin, instance.id
                ),
            )
        })?;
        let declared = caller
            .package()
            .requires()
            .iter()
            .chain(caller.package().optional_requires().iter())
            .any(|dependency| dependency.as_str() == name);
        if !declared {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ServiceRejected,
                format!(
                    "the caller package {} does not declare a dependency on service `{name}`",
                    caller.package().id()
                ),
            ));
        }
        let key = ServiceKey::<dyn LuaService>::from_name(KernelName::from(name.as_str()));
        let resolved = instance.scope.resolve_leased(key).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ServiceRejected,
                format!("service `{name}` is not available in this app instance: {error}"),
            )
        })?;
        let generation = resolved.lease().generation();
        let provider = instance
            .active_package_runtimes()
            .into_iter()
            .find(|(_, runtime)| runtime.is_active() && runtime.generation() == generation)
            .map(|(plugin_id, _)| plugin_id)
            .ok_or_else(|| {
                LuaHostError::new(
                    LuaHostErrorCode::ServiceRejected,
                    format!("service `{name}` generation {generation} is not active"),
                )
            })?;
        if provider == executing_plugin {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ServiceRejected,
                format!(
                    "service `{name}` belongs to the caller realm and cannot be called synchronously"
                ),
            ));
        }
        let _blocked = instance
            .try_block_realm(&executing_plugin, std::slice::from_ref(&provider))
            .map_err(|blocked| {
                LuaHostError::new(
                    LuaHostErrorCode::ServiceRejected,
                    format!(
                        "service `{name}` belongs to blocked realm {blocked} and cannot be called synchronously"
                    ),
                )
            })?;
        let callee_context =
            service_callee_context(&instance, &provider, generation, &subject, context);
        let result = block_on_cancellable(
            resolved.call(arguments, &callee_context),
            context.cancellation(),
        )?;
        let value = result.map_err(service_callback_error)?;
        if context.is_cancelled() {
            return Err(cancelled("the service call finished after cancellation"));
        }
        if instance.is_stopped() || instance.scope.is_closed() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the app instance stopped while the service call ran",
            ));
        }
        extensions::validate_host_value(&value, &state.value_limits, 0).map_err(|message| {
            LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!("the service result is invalid: {message}"),
            )
        })?;
        Ok(value)
    }

    fn take_run_input(&self, context: &CallContext) -> Result<Option<HostValue>, LuaHostError> {
        let state = self.state()?;
        let _live = state.running_instance(context)?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the run input request was cancelled before dispatch",
            ));
        }
        let input = state
            .take_run_input_for_context(context)
            .map_err(run_input_error)?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the run input request finished after cancellation",
            ));
        }
        Ok(input.map(RunInput::into_input))
    }

    fn emit_event(
        &self,
        request: HostEventEmission,
        continuation: HostContinuation,
        context: &CallContext,
    ) -> Result<(), LuaHostError> {
        let state = self.state()?;
        state.running_instance(context).map_err(|error| {
            LuaHostError::new(LuaHostErrorCode::EventRejected, error.to_string())
        })?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the scoped event emission was cancelled before dispatch",
            ));
        }
        if request.name.is_empty() || request.name.len() > 128 {
            return Err(LuaHostError::new(
                LuaHostErrorCode::EventRejected,
                "the event name must contain between one and 128 bytes",
            ));
        }
        let binding = state
            .resolve_caller_binding(context)
            .map_err(event_rejected)?;
        let instance = binding.instance;
        let scope_id = match request.scope {
            LuaEventScope::Instance => binding.runtime.provider_scope_id(),
            LuaEventScope::Local => binding.runtime.private_scope_id(),
        };
        if context.is_cancelled() {
            return Err(cancelled(
                "the scoped event emission was cancelled before dispatch",
            ));
        }
        let key = match request.mode {
            LuaEventMode::Notify => EventKey::<HostValue>::notify_named(request.name),
            LuaEventMode::Transform => EventKey::<HostValue>::transform_named(request.name),
            LuaEventMode::Intercept => EventKey::<HostValue>::intercept_named(request.name),
        };
        let payload = request.payload;
        let kernel_cancellation = KernelCancellation::new();
        let lua_cancellation = context.cancellation().clone();
        let task_state = Arc::clone(&state);
        let task_instance = Arc::clone(&instance);
        let task = async move {
            let emit = task_state.kernel.emit_with_cancellation(
                key,
                scope_id,
                Arc::new(payload),
                Some(&kernel_cancellation),
            );
            let mut emit = Box::pin(emit);
            let mut wait = Box::pin(lua_cancellation.cancelled());
            let mut cancelled_flag = false;
            let result = std::future::poll_fn(|context| {
                if !cancelled_flag && wait.as_mut().poll(context).is_ready() {
                    cancelled_flag = true;
                    kernel_cancellation.cancel();
                }
                emit.as_mut().poll(context)
            })
            .await;
            if cancelled_flag || lua_cancellation.is_cancelled() {
                let _settled = continuation.cancel();
                return;
            }
            if task_instance.is_stopped() || task_instance.scope.is_closed() {
                let _settled = continuation.fail(LuaHostError::new(
                    LuaHostErrorCode::RealmClosed,
                    "the app instance stopped while the scoped event was dispatched",
                ));
                return;
            }
            match result {
                Ok(report) => {
                    let invoked = i64::try_from(report.invoked()).unwrap_or(i64::MAX);
                    let failures = i64::try_from(report.failures().len()).unwrap_or(i64::MAX);
                    let value = HostValue::map([
                        ("invoked".to_owned(), HostValue::Integer(invoked)),
                        ("stopped".to_owned(), HostValue::Bool(report.stopped())),
                        ("failures".to_owned(), HostValue::Integer(failures)),
                        ("payload".to_owned(), (**report.payload()).clone()),
                    ]);
                    let _settled = continuation.complete(value);
                }
                Err(error) => {
                    let _settled = continuation.fail(LuaHostError::new(
                        LuaHostErrorCode::EventRejected,
                        format!("the scoped event dispatch failed: {error}"),
                    ));
                }
            }
        };
        let _receiver = state.host.spawn(task)?;
        Ok(())
    }

    fn storage_read(
        &self,
        scope: HostStorageScope,
        key: &str,
        context: &CallContext,
    ) -> Result<Option<Vec<u8>>, LuaHostError> {
        let call = self.authorize_storage(scope, context)?;
        validate_storage_key(key)?;
        let access = call.issue_access(context)?;
        let outcome = call.backend.read(&access, key);
        finish_storage(&call, context, &access, "read", outcome)
    }

    fn storage_write(
        &self,
        scope: HostStorageScope,
        key: &str,
        value: &[u8],
        context: &CallContext,
    ) -> Result<(), LuaHostError> {
        let call = self.authorize_storage(scope, context)?;
        validate_storage_key(key)?;
        validate_storage_value(&call.state, value)?;
        let access = call.issue_access(context)?;
        let outcome = call.backend.write(&access, key, value);
        finish_storage(&call, context, &access, "write", outcome)
    }

    fn storage_delete(
        &self,
        scope: HostStorageScope,
        key: &str,
        context: &CallContext,
    ) -> Result<bool, LuaHostError> {
        let call = self.authorize_storage(scope, context)?;
        validate_storage_key(key)?;
        let access = call.issue_access(context)?;
        let outcome = call.backend.delete(&access, key);
        finish_storage(&call, context, &access, "delete", outcome)
    }

    fn storage_exists(
        &self,
        scope: HostStorageScope,
        key: &str,
        context: &CallContext,
    ) -> Result<bool, LuaHostError> {
        let call = self.authorize_storage(scope, context)?;
        validate_storage_key(key)?;
        let access = call.issue_access(context)?;
        let outcome = call.backend.exists(&access, key);
        finish_storage(&call, context, &access, "exists", outcome)
    }

    fn storage_list(
        &self,
        scope: HostStorageScope,
        prefix: Option<&str>,
        limit: usize,
        context: &CallContext,
    ) -> Result<Vec<HostStorageEntry>, LuaHostError> {
        let call = self.authorize_storage(scope, context)?;
        if let Some(prefix) = prefix {
            validate_storage_prefix(prefix)?;
        }
        validate_storage_list_limit(limit)?;
        let access = call.issue_access(context)?;
        let outcome = call.backend.list(&access, prefix, limit);
        let entries: Vec<StorageEntry> = finish_storage(&call, context, &access, "list", outcome)?;
        Ok(entries
            .into_iter()
            .map(|entry| HostStorageEntry {
                key: entry.key().to_owned(),
                bytes: entry.value_bytes(),
            })
            .collect())
    }

    fn network_request(
        &self,
        request: HostNetworkRequest,
        context: &CallContext,
    ) -> Result<Vec<u8>, LuaHostError> {
        let state = self.state()?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the network request was cancelled before dispatch",
            ));
        }
        let backend = state.network.backend().map_err(network_lua_error)?;
        let host = crate::capability::NetworkHost::new(request.host).map_err(|_| {
            network_lua_error(network_runtime_error(
                NetworkError::new(
                    NetworkErrorCode::InvalidHost,
                    "the network host failed validation",
                ),
                "request validation",
            ))
        })?;
        let payload_limit = MAX_NETWORK_PAYLOAD_BYTES.min(state.value_limits.max_string_bytes);
        if request.payload.len() > payload_limit {
            return Err(network_lua_error(network_runtime_error(
                NetworkError::new(
                    NetworkErrorCode::RequestTooLarge,
                    "the network payload exceeds the runtime bound",
                ),
                "request validation",
            )));
        }
        let backend_host = BackendNetworkHost::new(host.as_str()).map_err(|error| {
            network_lua_error(network_runtime_error(error, "request validation"))
        })?;
        let mut backend_request = NetworkRequest::new(backend_host.clone(), request.payload);
        if let Some(timeout) = request.timeout {
            if timeout.is_zero() || timeout > Duration::from_millis(MAX_NETWORK_TIMEOUT_MS) {
                return Err(network_lua_error(network_runtime_error(
                    NetworkError::new(
                        NetworkErrorCode::InvalidRequest,
                        "the network timeout is out of bounds",
                    ),
                    "request validation",
                )));
            }
            backend_request = backend_request.with_timeout(timeout).map_err(|error| {
                network_lua_error(network_runtime_error(error, "request validation"))
            })?;
        }
        let (_instance, subject) = state
            .resolve_caller_subject(context)
            .map_err(|error| network_capability_rejected(error, &host))?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the network request was cancelled before dispatch",
            ));
        }
        let capability_request = CapabilityRequest::Network(host.clone());
        state
            .capabilities
            .check(&subject, &capability_request)
            .map_err(|error| network_capability_rejected(error, &host))?;
        let authorize_state = Arc::clone(&state);
        let authorize_subject = subject.clone();
        let authorize_request = capability_request.clone();
        let (access, call) = state
            .network
            .begin_call(&subject, &backend_host, || {
                if context.is_cancelled() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::Cancelled,
                        "the network request was cancelled before access issuance",
                    ));
                }
                authorize_state
                    .capabilities
                    .check(&authorize_subject, &authorize_request)
                    .map(|_grant| ())
            })
            .map_err(network_lua_error)?;
        let kernel_cancellation = call.cancellation().clone();
        let task_cancellation = kernel_cancellation.clone();
        let caller_cancellation = context.cancellation().clone();
        let task_access = access.clone();
        let receiver = state
            .host
            .spawn(async move {
                let send = backend.send(&task_access, backend_request, Some(&task_cancellation));
                let mut send = Box::pin(send);
                let mut caller = Box::pin(caller_cancellation.cancelled());
                std::future::poll_fn(|task_context| {
                    if caller.as_mut().poll(task_context).is_ready() {
                        task_cancellation.cancel();
                    }
                    send.as_mut().poll(task_context)
                })
                .await
            })
            .map_err(|error| {
                network_lua_error(RuntimeError::new(
                    RuntimeErrorCode::NetworkUnavailable,
                    format!("[NETWORK_UNAVAILABLE] {}", error.message()),
                ))
            })?;
        let waited = block_on_cancellable_kernel(
            host_result(receiver),
            context.cancellation(),
            &kernel_cancellation,
        );
        if let Err(error) = state.capabilities.check(&subject, &capability_request) {
            state.network.revoke_subject(&subject);
            return Err(network_capability_rejected(error, &host));
        }
        if !state.network.holds(&subject, &backend_host, &access) {
            return Err(network_capability_rejected(
                RuntimeError::new(
                    RuntimeErrorCode::CapabilityRevoked,
                    "the network access was revoked while the request was running",
                ),
                &host,
            ));
        }
        if context.is_cancelled() {
            return Err(cancelled(
                "the network request was cancelled before its result was returned",
            ));
        }
        let response = match waited {
            Ok(Ok(Ok(response))) => response,
            Ok(Ok(Err(error))) => {
                return Err(network_lua_error(network_runtime_error(error, "request")))
            }
            Ok(Err(_)) => {
                return Err(network_lua_error(network_runtime_error(
                    NetworkError::new(
                        NetworkErrorCode::Unavailable,
                        "the host executor dropped the network result",
                    ),
                    "request",
                )))
            }
            Err(_) => {
                return Err(cancelled(
                    "the network request was cancelled while it was running",
                ))
            }
        };
        if response.payload().len() > MAX_NETWORK_RESPONSE_BYTES {
            return Err(network_lua_error(network_runtime_error(
                NetworkError::new(
                    NetworkErrorCode::ResponseTooLarge,
                    "the network response exceeds the runtime bound",
                ),
                "request",
            )));
        }
        Ok(response.into_payload())
    }

    fn process_run(
        &self,
        request: HostProcessRequest,
        context: &CallContext,
    ) -> Result<HostProcessOutput, LuaHostError> {
        let state = self.state()?;
        if context.is_cancelled() {
            return Err(cancelled("the process run was cancelled before dispatch"));
        }
        let backend = state.process.backend().map_err(process_lua_error)?;
        if let Some(timeout) = request.timeout {
            if timeout.is_zero() || timeout > Duration::from_millis(MAX_PROCESS_TIMEOUT_MS) {
                return Err(process_protocol_error(ProcessErrorCode::InvalidRequest));
            }
        }
        if request.args.len() > MAX_PROCESS_ARGUMENTS {
            return Err(process_protocol_error(ProcessErrorCode::ArgumentDenied));
        }
        let mut argument_bytes = 0usize;
        for arg in &request.args {
            argument_bytes = argument_bytes
                .checked_add(arg.len())
                .ok_or_else(|| process_protocol_error(ProcessErrorCode::ArgumentDenied))?;
            if argument_bytes > MAX_PROCESS_ARGUMENT_BYTES {
                return Err(process_protocol_error(ProcessErrorCode::ArgumentDenied));
            }
        }
        let program = request.program;
        let mut backend_request =
            ProcessRequest::new(program.clone(), request.args).map_err(|error| {
                process_lua_error(process_runtime_error(error, "request validation"))
            })?;
        if let Some(timeout) = request.timeout {
            backend_request = backend_request.with_timeout(timeout).map_err(|error| {
                process_lua_error(process_runtime_error(error, "request validation"))
            })?;
        }
        let sandbox = match request.sandbox {
            HostProcessSandbox::HostPolicyOnly => ProcessSandbox::HostPolicyOnly,
            HostProcessSandbox::OsIsolation => ProcessSandbox::OsIsolation,
        };
        let backend_request = backend_request.with_sandbox(sandbox);
        let (_instance, subject) = state
            .resolve_caller_subject(context)
            .map_err(process_capability_rejected)?;
        if context.is_cancelled() {
            return Err(cancelled("the process run was cancelled before dispatch"));
        }
        let capability_request = CapabilityRequest::Process;
        state
            .capabilities
            .check(&subject, &capability_request)
            .map_err(process_capability_rejected)?;
        let authorize_state = Arc::clone(&state);
        let authorize_subject = subject.clone();
        let (access, call) = state
            .process
            .begin_call(&subject, &program, || {
                if context.is_cancelled() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::Cancelled,
                        "the process run was cancelled before access issuance",
                    ));
                }
                authorize_state
                    .capabilities
                    .check(&authorize_subject, &capability_request)
                    .map(|_grant| ())
            })
            .map_err(process_lua_error)?;
        let kernel_cancellation = call.cancellation().clone();
        let run_cancellation = kernel_cancellation.clone();
        let forward_cancellation = kernel_cancellation.clone();
        let caller_cancellation = context.cancellation().clone();
        let backend_for_task = Arc::clone(&backend);
        let task_access = access.clone();
        let receiver = state
            .host
            .spawn(async move {
                let join = tokio::task::spawn_blocking(move || {
                    backend_for_task.run(&task_access, backend_request, Some(&run_cancellation))
                });
                let mut join = Box::pin(join);
                let mut caller = Box::pin(caller_cancellation.cancelled());
                std::future::poll_fn(|task_context| {
                    if caller.as_mut().poll(task_context).is_ready() {
                        forward_cancellation.cancel();
                    }
                    match join.as_mut().poll(task_context) {
                        Poll::Ready(Ok(output)) => Poll::Ready(output),
                        Poll::Ready(Err(_)) => Poll::Ready(Err(ProcessError::new(
                            ProcessErrorCode::IoFailed,
                            "the process worker task failed",
                        ))),
                        Poll::Pending => Poll::Pending,
                    }
                })
                .await
            })
            .map_err(|error| {
                process_lua_error(RuntimeError::new(
                    RuntimeErrorCode::ProcessUnavailable,
                    format!("[PROCESS_UNAVAILABLE] {}", error.message()),
                ))
            })?;
        let waited = block_on_cancellable_kernel(
            host_result(receiver),
            context.cancellation(),
            &kernel_cancellation,
        );
        if let Err(error) = state.capabilities.check(&subject, &capability_request) {
            state.process.revoke_subject(&subject);
            return Err(process_capability_rejected(error));
        }
        if !state.process.holds(&subject, &program, &access) {
            return Err(process_capability_rejected(RuntimeError::new(
                RuntimeErrorCode::CapabilityRevoked,
                "the process access was revoked while the process was running",
            )));
        }
        if context.is_cancelled() {
            return Err(cancelled(
                "the process run was cancelled before its result was returned",
            ));
        }
        let output = match waited {
            Ok(Ok(Ok(output))) => output,
            Ok(Ok(Err(error))) => {
                return Err(process_lua_error(process_runtime_error(error, "run")))
            }
            Ok(Err(_)) => {
                return Err(process_lua_error(process_runtime_error(
                    ProcessError::new(
                        ProcessErrorCode::Unavailable,
                        "the host executor dropped the process result",
                    ),
                    "run",
                )))
            }
            Err(_) => {
                return Err(cancelled(
                    "the process run was cancelled while it was running",
                ))
            }
        };
        let (stdout, stderr, exit_code, success) = output.into_parts();
        if stdout.len() > MAX_PROCESS_STDOUT_BYTES || stderr.len() > MAX_PROCESS_STDERR_BYTES {
            return Err(process_lua_error(process_runtime_error(
                ProcessError::new(
                    ProcessErrorCode::OutputLimitExceeded,
                    "the process output exceeds the runtime bound",
                ),
                "run",
            )));
        }
        Ok(HostProcessOutput {
            stdout,
            stderr,
            exit_code,
            success,
        })
    }
}

impl RuntimeDispatcher {
    /// Resolves and authorizes one storage call before any backend access or
    /// access issuance.
    ///
    /// The backend must be configured, the caller context must identify a live
    /// app instance and active plugin activation, and the Host Capability
    /// Broker must hold the exact host-approved `Storage(scope)` grant for
    /// that live subject. A missing, foreign, stopped or undeclared caller
    /// fails closed before any storage namespace is created or touched.
    fn authorize_storage(
        &self,
        scope: HostStorageScope,
        context: &CallContext,
    ) -> Result<AuthorizedStorageCall, LuaHostError> {
        let state = self.state()?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the storage operation was cancelled before dispatch",
            ));
        }
        let backend = state.storage.backend().map_err(storage_lua_error)?;
        let runtime_scope = runtime_storage_scope(scope);
        let (_instance, subject) = state
            .resolve_caller_subject(context)
            .map_err(|error| storage_capability_rejected(error, runtime_scope))?;
        let request = CapabilityRequest::Storage(runtime_scope);
        state
            .capabilities
            .check(&subject, &request)
            .map_err(|error| storage_capability_rejected(error, runtime_scope))?;
        if context.is_cancelled() {
            return Err(cancelled(
                "the storage operation was cancelled before dispatch",
            ));
        }
        Ok(AuthorizedStorageCall {
            state,
            backend,
            subject,
            scope: runtime_scope,
        })
    }
}

struct AuthorizedStorageCall {
    state: Arc<RuntimeState>,
    backend: Arc<dyn StorageBackend>,
    subject: CapabilitySubject,
    scope: StorageScope,
}

impl AuthorizedStorageCall {
    /// Returns the cached or freshly issued storage access for this exact
    /// caller subject and scope.
    ///
    /// The capability decision is rechecked while the issuance lock is held so
    /// a concurrent revocation cannot leave a live access for a revoked
    /// activation.
    fn issue_access(&self, context: &CallContext) -> Result<StorageAccess, LuaHostError> {
        let request = CapabilityRequest::Storage(self.scope);
        let state = Arc::clone(&self.state);
        let subject = self.subject.clone();
        let access = self
            .state
            .storage
            .access_for(&self.subject, self.scope, || {
                if context.is_cancelled() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::Cancelled,
                        "the storage operation was cancelled before access issuance",
                    ));
                }
                state
                    .capabilities
                    .check(&subject, &request)
                    .map(|_grant| ())
            })
            .map_err(storage_lua_error)?;
        Ok(access)
    }
}

/// Checks cancellation, revocation and token liveness after a backend storage
/// operation and before its result crosses back to Lua.
///
/// A newer revocation or cancellation wins over a completed backend operation;
/// the backend operation remains atomic, and a write or delete side effect is
/// never returned as a successful result after cancellation or revocation. A
/// broker denial observed after the backend operation also revokes this
/// subject's cached storage accesses fail-closed.
fn finish_storage<T>(
    call: &AuthorizedStorageCall,
    context: &CallContext,
    access: &StorageAccess,
    operation: &str,
    outcome: Result<T, StorageError>,
) -> Result<T, LuaHostError> {
    if context.is_cancelled() {
        return Err(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            format!("the storage {operation} finished after cancellation"),
        ));
    }
    let value =
        outcome.map_err(|error| storage_lua_error(storage_runtime_error(error, operation)))?;
    let request = CapabilityRequest::Storage(call.scope);
    if let Err(error) = call.state.capabilities.check(&call.subject, &request) {
        call.state.storage.revoke_subject(&call.subject);
        return Err(storage_capability_rejected(error, call.scope));
    }
    if !call.state.storage.holds(&call.subject, call.scope, access) {
        return Err(storage_capability_rejected(
            RuntimeError::new(
                RuntimeErrorCode::CapabilityRevoked,
                "the storage access was revoked while the operation was running",
            ),
            call.scope,
        ));
    }
    Ok(value)
}

const fn runtime_storage_scope(scope: HostStorageScope) -> StorageScope {
    match scope {
        HostStorageScope::App => StorageScope::App,
        HostStorageScope::Instance => StorageScope::Instance,
    }
}

/// Maps one runtime storage failure into the Lua host storage error
/// vocabulary while preserving the stable runtime classification in the
/// message. Caller cancellation keeps `CANCELLED`.
fn storage_lua_error(error: RuntimeError) -> LuaHostError {
    let code = match error.code() {
        RuntimeErrorCode::StorageUnavailable => LuaHostErrorCode::StorageUnavailable,
        RuntimeErrorCode::StorageRejected => LuaHostErrorCode::StorageRejected,
        RuntimeErrorCode::StorageFailed => LuaHostErrorCode::StorageFailed,
        RuntimeErrorCode::Cancelled => LuaHostErrorCode::Cancelled,
        RuntimeErrorCode::CapabilityDenied
        | RuntimeErrorCode::CapabilityUndeclared
        | RuntimeErrorCode::CapabilityRevoked => LuaHostErrorCode::StorageRejected,
        _ => LuaHostErrorCode::HostFailed,
    };
    let message = match error.code() {
        RuntimeErrorCode::CapabilityDenied
        | RuntimeErrorCode::CapabilityUndeclared
        | RuntimeErrorCode::CapabilityRevoked => {
            format!("[{}] {}", error.code(), error.message())
        }
        _ => error.message().to_owned(),
    };
    LuaHostError::new(code, message)
}

/// Maps one capability rejection for a storage operation into a structured
/// storage rejection with scope-specific recovery guidance.
fn storage_capability_rejected(error: RuntimeError, scope: StorageScope) -> LuaHostError {
    let scope_name = scope.as_str();
    let code = error.code();
    let recovery = match code {
        RuntimeErrorCode::CapabilityUndeclared => format!(
            "declare CapabilityRequest::Storage({scope_name}) for this plugin activation and have the host approve CapabilityGrant::Storage({scope_name})"
        ),
        RuntimeErrorCode::CapabilityDenied => format!(
            "have the host approve CapabilityGrant::Storage({scope_name}) for this plugin activation"
        ),
        RuntimeErrorCode::CapabilityRevoked => {
            "the activation capability authority was revoked; reload the package and obtain a fresh host approval".to_owned()
        }
        _ => format!(
            "obtain a host-approved Storage({scope_name}) capability for this plugin activation"
        ),
    };
    LuaHostError::new(
        LuaHostErrorCode::StorageRejected,
        format!("[{code}] {}; recovery: {recovery}", error.message()),
    )
}

/// Maps one runtime network failure into the Lua host network error vocabulary
/// while preserving the stable runtime classification in the message.
/// Caller cancellation keeps `CANCELLED`.
fn network_lua_error(error: RuntimeError) -> LuaHostError {
    let code = match error.code() {
        RuntimeErrorCode::NetworkUnavailable => LuaHostErrorCode::NetworkUnavailable,
        RuntimeErrorCode::NetworkRejected => LuaHostErrorCode::NetworkRejected,
        RuntimeErrorCode::NetworkFailed => LuaHostErrorCode::NetworkFailed,
        RuntimeErrorCode::Cancelled => LuaHostErrorCode::Cancelled,
        RuntimeErrorCode::CapabilityDenied
        | RuntimeErrorCode::CapabilityUndeclared
        | RuntimeErrorCode::CapabilityRevoked => LuaHostErrorCode::NetworkRejected,
        _ => LuaHostErrorCode::HostFailed,
    };
    let message = match error.code() {
        RuntimeErrorCode::CapabilityDenied
        | RuntimeErrorCode::CapabilityUndeclared
        | RuntimeErrorCode::CapabilityRevoked => {
            format!("[{}] {}", error.code(), error.message())
        }
        _ => error.message().to_owned(),
    };
    LuaHostError::new(code, message)
}

/// Maps one capability rejection for a network request into a structured
/// network rejection with exact-host recovery guidance.
fn network_capability_rejected(error: RuntimeError, host: &NetworkHost) -> LuaHostError {
    let code = error.code();
    let recovery = match code {
        RuntimeErrorCode::CapabilityUndeclared => format!(
            "declare CapabilityRequest::Network({host}) for this plugin activation and have the host approve CapabilityGrant::Network({host})"
        ),
        RuntimeErrorCode::CapabilityDenied => format!(
            "have the host approve CapabilityGrant::Network({host}) for this plugin activation"
        ),
        RuntimeErrorCode::CapabilityRevoked => {
            "the activation capability authority was revoked; reload the package and obtain a fresh host approval".to_owned()
        }
        _ => format!(
            "obtain a host-approved Network({host}) capability for this plugin activation"
        ),
    };
    LuaHostError::new(
        LuaHostErrorCode::NetworkRejected,
        format!("[{code}] {}; recovery: {recovery}", error.message()),
    )
}

/// Maps one runtime process failure into the Lua host process error vocabulary
/// while preserving the stable runtime classification in the message.
/// Caller cancellation keeps `CANCELLED`.
fn process_lua_error(error: RuntimeError) -> LuaHostError {
    let code = match error.code() {
        RuntimeErrorCode::ProcessUnavailable => LuaHostErrorCode::ProcessUnavailable,
        RuntimeErrorCode::ProcessRejected => LuaHostErrorCode::ProcessRejected,
        RuntimeErrorCode::ProcessFailed => LuaHostErrorCode::ProcessFailed,
        RuntimeErrorCode::Cancelled => LuaHostErrorCode::Cancelled,
        RuntimeErrorCode::CapabilityDenied
        | RuntimeErrorCode::CapabilityUndeclared
        | RuntimeErrorCode::CapabilityRevoked => LuaHostErrorCode::ProcessRejected,
        _ => LuaHostErrorCode::HostFailed,
    };
    let message = match error.code() {
        RuntimeErrorCode::CapabilityDenied
        | RuntimeErrorCode::CapabilityUndeclared
        | RuntimeErrorCode::CapabilityRevoked => {
            format!("[{}] {}", error.code(), error.message())
        }
        _ => error.message().to_owned(),
    };
    LuaHostError::new(code, message)
}

/// Maps one capability rejection for a process run into a structured process
/// rejection with recovery guidance.
fn process_capability_rejected(error: RuntimeError) -> LuaHostError {
    let code = error.code();
    let recovery = match code {
        RuntimeErrorCode::CapabilityUndeclared => {
            "declare CapabilityRequest::Process for this plugin activation and have the host approve CapabilityGrant::Process"
        }
        RuntimeErrorCode::CapabilityDenied => {
            "have the host approve CapabilityGrant::Process for this plugin activation"
        }
        RuntimeErrorCode::CapabilityRevoked => {
            "the activation capability authority was revoked; reload the package and obtain a fresh host approval"
        }
        _ => "obtain a host-approved Process capability for this plugin activation",
    };
    LuaHostError::new(
        LuaHostErrorCode::ProcessRejected,
        format!("[{code}] {}; recovery: {recovery}", error.message()),
    )
}

/// Maps one process protocol validation failure into a structured process
/// rejection.
fn process_protocol_error(code: ProcessErrorCode) -> LuaHostError {
    process_lua_error(process_runtime_error(
        ProcessError::new(code, "the process request failed validation"),
        "request validation",
    ))
}

fn storage_argument_rejected(code: &str, detail: impl AsRef<str>) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::StorageRejected,
        format!("[{code}] {}", detail.as_ref()),
    )
}

fn validate_storage_key(key: &str) -> Result<(), LuaHostError> {
    if key.is_empty() {
        return Err(storage_argument_rejected(
            "STORAGE_INVALID_KEY",
            "the storage key must not be empty",
        ));
    }
    if key.len() > MAX_STORAGE_KEY_BYTES {
        return Err(storage_argument_rejected(
            "STORAGE_INVALID_KEY",
            format!("the storage key must be at most {MAX_STORAGE_KEY_BYTES} UTF-8 bytes"),
        ));
    }
    Ok(())
}

fn validate_storage_prefix(prefix: &str) -> Result<(), LuaHostError> {
    if prefix.is_empty() {
        return Err(storage_argument_rejected(
            "STORAGE_INVALID_KEY",
            "the storage list prefix must not be empty",
        ));
    }
    if prefix.len() > MAX_STORAGE_PREFIX_BYTES {
        return Err(storage_argument_rejected(
            "STORAGE_INVALID_KEY",
            format!(
                "the storage list prefix must be at most {MAX_STORAGE_PREFIX_BYTES} UTF-8 bytes"
            ),
        ));
    }
    Ok(())
}

fn validate_storage_value(state: &RuntimeState, value: &[u8]) -> Result<(), LuaHostError> {
    let limit = MAX_STORAGE_VALUE_BYTES.min(state.value_limits.max_string_bytes);
    if value.len() > limit {
        return Err(storage_argument_rejected(
            "STORAGE_QUOTA_EXCEEDED",
            format!("the storage value must be at most {limit} bytes"),
        ));
    }
    Ok(())
}

fn validate_storage_list_limit(limit: usize) -> Result<(), LuaHostError> {
    if limit == 0 || limit > MAX_STORAGE_LIST_ENTRIES {
        return Err(storage_argument_rejected(
            "STORAGE_INVALID_ARGUMENT",
            format!("the storage list limit must be between 1 and {MAX_STORAGE_LIST_ENTRIES}"),
        ));
    }
    Ok(())
}

/// Maps one durable tool fact persistence failure into the Lua host error
/// vocabulary while preserving the structured event log code in the message.
fn tool_persistence_error(error: RuntimeError, fact: &str) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::HostFailed,
        format!("the durable {fact} could not be recorded: {error}"),
    )
}

/// Builds one runtime interaction prompt from the Lua host approval request.
///
/// The interaction kind is the single closed `interaction/v1` value (approval)
/// and the runtime enforces the protocol title, body and payload bounds.
fn interaction_prompt(request: HostInteractionRequest) -> Result<InteractionPrompt, LuaHostError> {
    let prompt = InteractionPrompt::new(InteractionKind::Approval, request.title, request.payload)
        .map_err(interaction_error)?;
    match request.body {
        Some(body) => prompt.with_body(body).map_err(interaction_error),
        None => Ok(prompt),
    }
}

/// Builds the bounded result table delivered to the waiting Lua task.
fn interaction_resolution_value(resolution: &InteractionResolution) -> HostValue {
    HostValue::map([
        (
            "request_id".to_owned(),
            HostValue::String(resolution.request_id().to_string()),
        ),
        (
            "decision".to_owned(),
            HostValue::String(resolution.decision().as_str().to_owned()),
        ),
        ("payload".to_owned(), resolution.payload().clone()),
    ])
}

/// Maps one scoped event failure into the Lua host vocabulary.
///
/// Caller binding, scope and dispatch failures become
/// [`LuaHostErrorCode::EventRejected`] so a Lua task cannot mistake a foreign,
/// stale or closed scope for a delivered event.
fn ui_asset_rejected(error: RuntimeError) -> LuaHostError {
    if error.code() == RuntimeErrorCode::Cancelled {
        cancelled("the UI asset lookup was cancelled")
    } else {
        LuaHostError::new(
            LuaHostErrorCode::UiAssetRejected,
            format!("[{}] {}", error.code(), error.message()),
        )
    }
}

fn ui_asset_capability_rejected(error: RuntimeError) -> LuaHostError {
    let code = error.code();
    let recovery = match code {
        RuntimeErrorCode::CapabilityUndeclared => {
            "declare CapabilityRequest::LocalAsset for this plugin activation and have the host approve CapabilityGrant::LocalAsset"
        }
        RuntimeErrorCode::CapabilityDenied => {
            "have the host approve CapabilityGrant::LocalAsset for this plugin activation"
        }
        RuntimeErrorCode::CapabilityRevoked => {
            "the activation authority was revoked; reload the package and obtain a fresh host approval"
        }
        _ => "obtain a host-approved LocalAsset capability for this plugin activation",
    };
    LuaHostError::new(
        LuaHostErrorCode::UiAssetRejected,
        format!("[{code}] {}; recovery: {recovery}", error.message()),
    )
}

fn event_rejected(error: RuntimeError) -> LuaHostError {
    if error.code() == RuntimeErrorCode::Cancelled {
        cancelled("the scoped event emission was cancelled")
    } else {
        LuaHostError::new(
            LuaHostErrorCode::EventRejected,
            format!("{}: {}", error.code(), error.message()),
        )
    }
}

/// Maps one runtime job failure into the Lua host error vocabulary.
///
/// Runtime job codes keep their stable `JOB_*` classification so a Lua caller
/// can branch on capacity, rejection, not-found, cancellation and supervision
/// failures; caller cancellation keeps `CANCELLED` and any other failure keeps
/// a structured host failure with the runtime code preserved in the message.
fn job_error(error: RuntimeError) -> LuaHostError {
    let code = match error.code() {
        RuntimeErrorCode::JobRejected => LuaHostErrorCode::JobRejected,
        RuntimeErrorCode::JobFull => LuaHostErrorCode::JobFull,
        RuntimeErrorCode::JobNotFound => LuaHostErrorCode::JobNotFound,
        RuntimeErrorCode::JobCancelled => LuaHostErrorCode::JobCancelled,
        RuntimeErrorCode::JobFailed => LuaHostErrorCode::JobFailed,
        RuntimeErrorCode::Cancelled => LuaHostErrorCode::Cancelled,
        _ => LuaHostErrorCode::HostFailed,
    };
    LuaHostError::new(code, error.to_string())
}

/// Maps one runtime log rejection into the Lua host error vocabulary.
///
/// A full bounded sink maps to [`LuaHostErrorCode::QueueFull`] while
/// preserving the stable `LOG_FULL` runtime classification in the message. A
/// rejected caller binding maps to [`LuaHostErrorCode::HostFailed`] with the
/// stable `LOG_REJECTED` classification preserved; caller cancellation keeps
/// [`LuaHostErrorCode::Cancelled`]. Error messages never include rejected
/// message text, field keys or field values.
fn log_error(error: RuntimeError) -> LuaHostError {
    let code = match error.code() {
        RuntimeErrorCode::LogFull => LuaHostErrorCode::QueueFull,
        RuntimeErrorCode::LogRejected => LuaHostErrorCode::HostFailed,
        RuntimeErrorCode::Cancelled => LuaHostErrorCode::Cancelled,
        _ => LuaHostErrorCode::HostFailed,
    };
    LuaHostError::new(code, error.to_string())
}

/// Parses one host job number into a non-zero opaque job identity.
fn job_id_from_u64(job_id: u64) -> Result<JobId, LuaHostError> {
    JobId::new(job_id).ok_or_else(|| {
        LuaHostError::new(
            LuaHostErrorCode::JobRejected,
            "a job identity number must be greater than zero",
        )
    })
}

/// Maps one runtime interaction failure into the Lua host error vocabulary.
///
/// Runtime interaction rejections and invalid prompts become
/// [`LuaHostErrorCode::InteractionRejected`], revoked or cancelled waiters
/// become [`LuaHostErrorCode::InteractionCancelled`], caller cancellation keeps
/// [`LuaHostErrorCode::Cancelled`] and any other failure keeps a structured
/// host failure code with the runtime code preserved in the message.
fn interaction_error(error: RuntimeError) -> LuaHostError {
    let code = match error.code() {
        RuntimeErrorCode::InteractionRejected
        | RuntimeErrorCode::InvalidArgument
        | RuntimeErrorCode::InstanceNotFound
        | RuntimeErrorCode::InstanceStopped => LuaHostErrorCode::InteractionRejected,
        RuntimeErrorCode::InteractionCancelled => LuaHostErrorCode::InteractionCancelled,
        RuntimeErrorCode::Cancelled => LuaHostErrorCode::Cancelled,
        _ => LuaHostErrorCode::HostFailed,
    };
    LuaHostError::new(code, error.to_string())
}

/// Maps one runtime run-input rejection into the Lua host error vocabulary.
///
/// `take_run_input_for_context` reports `RUN_INPUT_REJECTED` for missing,
/// foreign, mismatched, cancelling, terminal or stopped-instance bindings;
/// the runtime value is preserved in the message and the stable code is
/// carried on `LuaHostError`. Any other runtime failure keeps a structured
/// host failure code instead of being flattened into an internal error.
fn run_input_error(error: RuntimeError) -> LuaHostError {
    let code = match error.code() {
        RuntimeErrorCode::RunInputRejected => LuaHostErrorCode::RunInputRejected,
        RuntimeErrorCode::Cancelled => LuaHostErrorCode::Cancelled,
        _ => LuaHostErrorCode::HostFailed,
    };
    LuaHostError::new(code, error.to_string())
}

/// The result of driving one streaming provider call on the host executor.
enum ModelStreamOutcome {
    /// The stream ended and its assembled response was validated by purr-kit.
    Generated(Box<GenerateResponse>),
    /// The caller context or target run was cancelled while streaming.
    Cancelled,
    /// Starting, reading or assembling the stream failed in the provider.
    ProviderFailed(purr_kit::Error),
}

/// Runs the non-streaming provider call on the host executor.
fn generate_whole_response(
    state: &Arc<RuntimeState>,
    context: &CallContext,
    model: &ModelRef,
    model_request: ModelRequest,
) -> Result<GenerateResponse, LuaHostError> {
    let provider = state.provider.clone();
    let model = model.clone();
    let receiver = state
        .host
        .spawn(async move { provider.generate(&model, model_request).await })?;
    let generated = block_on_cancellable(host_result(receiver), context.cancellation())?;
    generated?.map_err(provider_failure)
}

/// Runs one streaming provider call on the host executor and publishes its
/// transient chunks to the target run while waiting for the assembled answer.
fn stream_model_response(
    state: &Arc<RuntimeState>,
    context: &CallContext,
    model: &ModelRef,
    model_request: ModelRequest,
    run: ModelStreamRun,
) -> Result<GenerateResponse, LuaHostError> {
    let provider = state.provider.clone();
    let weak = Arc::downgrade(state);
    let model = model.clone();
    let context_cancellation = context.cancellation().clone();
    let run_id = run.run;
    let run_cancellation = run.cancellation;
    let limits = state.value_limits;
    let task = ModelStreamTask {
        state: weak,
        provider,
        model,
        model_request,
        run_id,
        context_cancellation,
        run_cancellation: run_cancellation.clone(),
        limits,
    };
    let receiver = state
        .host
        .spawn(async move { drive_model_stream(task).await })?;
    let outcome = block_on_cancellable(host_result(receiver), context.cancellation())?;
    if is_cancelled(context.cancellation(), &run_cancellation) {
        return Err(cancelled(
            "the model call was cancelled while its stream was running",
        ));
    }
    match outcome? {
        ModelStreamOutcome::Generated(response) => Ok(*response),
        ModelStreamOutcome::Cancelled => Err(cancelled(
            "the model call was cancelled while its stream was running",
        )),
        ModelStreamOutcome::ProviderFailed(error) => Err(provider_failure(error)),
    }
}

/// The inputs one host-executor streaming task owns.
struct ModelStreamTask {
    state: Weak<RuntimeState>,
    provider: Provider,
    model: ModelRef,
    model_request: ModelRequest,
    run_id: RunId,
    context_cancellation: Cancellation,
    run_cancellation: Cancellation,
    limits: ValueLimits,
}

/// Drives provider streaming on the runtime host executor.
///
/// The task holds only a weak runtime reference so a dropped runtime can shut
/// its host executor down without a task keeping the runtime state alive.
/// Chunks are forwarded between awaits; publication failures after run
/// termination are ignored, while cancellation stops the stream promptly.
async fn drive_model_stream(task: ModelStreamTask) -> ModelStreamOutcome {
    let ModelStreamTask {
        state,
        provider,
        model,
        model_request,
        run_id,
        context_cancellation,
        run_cancellation,
        limits,
    } = task;
    let opened = tokio::select! {
        biased;
        () = wait_cancelled(&context_cancellation, &run_cancellation) => None,
        result = provider.generate_stream(&model, model_request.clone()) => Some(result),
    };
    let mut stream = match opened {
        None => return ModelStreamOutcome::Cancelled,
        Some(Ok(stream)) => stream,
        Some(Err(error)) if error.kind == ErrorKind::Unsupported => {
            // Streaming is explicitly unsupported before any stream opened:
            // fall back to the whole-call door without fabricating chunks.
            let generated = tokio::select! {
                biased;
                () = wait_cancelled(&context_cancellation, &run_cancellation) => return ModelStreamOutcome::Cancelled,
                result = provider.generate(&model, model_request) => result,
            };
            return match generated {
                Ok(response) => ModelStreamOutcome::Generated(Box::new(response)),
                Err(error) => ModelStreamOutcome::ProviderFailed(error),
            };
        }
        Some(Err(error)) => return ModelStreamOutcome::ProviderFailed(error),
    };
    loop {
        let step = tokio::select! {
            biased;
            () = wait_cancelled(&context_cancellation, &run_cancellation) => None,
            next = stream.next() => Some(next),
        };
        match step {
            None => {
                stream.close().await;
                return ModelStreamOutcome::Cancelled;
            }
            Some(None) => break,
            Some(Some(Err(error))) => {
                stream.close().await;
                return ModelStreamOutcome::ProviderFailed(error);
            }
            Some(Some(Ok(event))) => {
                if is_cancelled(&context_cancellation, &run_cancellation) {
                    stream.close().await;
                    return ModelStreamOutcome::Cancelled;
                }
                publish_stream_event(&state, &run_id, &event, &limits);
            }
        }
    }
    if is_cancelled(&context_cancellation, &run_cancellation) {
        stream.close().await;
        return ModelStreamOutcome::Cancelled;
    }
    match stream.result() {
        Ok(response) => ModelStreamOutcome::Generated(Box::new(response)),
        Err(error) => ModelStreamOutcome::ProviderFailed(error),
    }
}

fn publish_stream_event(
    state: &Weak<RuntimeState>,
    run_id: &RunId,
    event: &StreamEvent,
    limits: &ValueLimits,
) {
    let Some(state) = state.upgrade() else {
        return;
    };
    for chunk in stream_event_chunks(event, limits) {
        if state
            .emit_run_event(run_id, RunEventKind::StreamChunk(chunk))
            .is_err()
        {
            break;
        }
    }
}

async fn wait_cancelled(context: &Cancellation, run: &Cancellation) {
    if is_cancelled(context, run) {
        return;
    }
    tokio::select! {
        () = context.cancelled() => {}
        () = run.cancelled() => {}
    }
}

fn is_cancelled(context: &Cancellation, run: &Cancellation) -> bool {
    context.is_cancelled() || run.is_cancelled()
}

fn provider_failure(error: purr_kit::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::HostFailed,
        format!("the model provider failed: {error}"),
    )
}

fn host_llm_response(
    state: &RuntimeState,
    response: GenerateResponse,
) -> Result<HostLlmResponse, LuaHostError> {
    let mut tool_calls = Vec::new();
    for part in &response.message.content.0 {
        if let Part::ToolCall { call } = part {
            let arguments = HostValue::from_json_str(call.arguments.raw(), &state.value_limits)?;
            tool_calls.push(HostToolCall {
                id: call.id.clone(),
                name: call.name.as_str().to_owned(),
                arguments,
            });
        }
    }
    Ok(HostLlmResponse {
        text: response.message.content.as_text(),
        model: response.model.as_str().to_owned(),
        finish: finish_name(response.finish).to_owned(),
        tool_calls,
    })
}

/// Maximum UTF-8 serialized size of one Lua service call argument value.
const MAX_SERVICE_ARGUMENT_BYTES: usize = 64 * 1024;

/// Maximum UTF-8 byte length of one hook failure diagnostic returned to Lua.
const MAX_HOOK_FAILURE_MESSAGE_BYTES: usize = 256;

fn backend_hook_mode(mode: LuaBackendHookMode) -> BackendHookMode {
    match mode {
        LuaBackendHookMode::Observe => BackendHookMode::Observe,
        LuaBackendHookMode::Transform => BackendHookMode::Transform,
        LuaBackendHookMode::Intercept => BackendHookMode::Intercept,
    }
}

fn extension_error(error: RuntimeError) -> LuaHostError {
    let code = match error.code() {
        RuntimeErrorCode::Cancelled => LuaHostErrorCode::Cancelled,
        RuntimeErrorCode::ExtensionRejected => LuaHostErrorCode::ExtensionRejected,
        RuntimeErrorCode::LuaFailed => LuaHostErrorCode::CallbackFailed,
        RuntimeErrorCode::InvalidArgument => LuaHostErrorCode::ValueInvalid,
        _ => LuaHostErrorCode::HostFailed,
    };
    LuaHostError::new(code, error.to_string())
}

fn service_callback_error(error: LuaHostError) -> LuaHostError {
    if error.code() == LuaHostErrorCode::Cancelled {
        return error;
    }
    LuaHostError::new(
        LuaHostErrorCode::ServiceFailed,
        format!("[{}] {}", error.code(), error.message()),
    )
}

fn bounded_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

fn cancelled(message: &'static str) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::Cancelled, message)
}

/// Drives one host result while observing the caller's cancellation token.
///
/// The receiver is a oneshot completed by a worker of the Tokio host executor,
/// so the future never owns provider work. A sender that disappears means the
/// host task panicked or the executor shut down; both are reported as a host
/// failure rather than as cancellation.
async fn host_result<T>(receiver: oneshot::Receiver<T>) -> Result<T, LuaHostError> {
    receiver.await.map_err(|_| {
        LuaHostError::new(
            LuaHostErrorCode::HostFailed,
            "the host executor dropped the model result",
        )
    })
}

/// Drives one host future while observing the caller's cancellation token.
///
/// The thread parks until a waker fires; it never polls in a loop. A future
/// that cannot be cancelled blocks this one calling realm thread only, not the
/// host executor or another realm. Callers outside a realm await the async API
/// instead of calling this function.
pub(crate) fn block_on_cancellable<F>(
    future: F,
    cancellation: &Cancellation,
) -> Result<F::Output, LuaHostError>
where
    F: Future,
{
    let mut future = Box::pin(future);
    let mut wait = Box::pin(cancellation.cancelled());
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(()) = wait.as_mut().poll(&mut context) {
            return Err(cancelled("the host operation was cancelled"));
        }
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Ok(output);
        }
        std::thread::park();
    }
}

/// Drives one host result while observing both the Lua caller's cancellation
/// token and a kernel cancellation token owned by the capability authority.
///
/// A capability revocation or instance stop cancels the kernel token, waking
/// the parked realm thread so it fails closed promptly even when the backend
/// takes longer to observe its own cancellation. The thread parks until a
/// waker fires and never polls in a loop.
fn block_on_cancellable_kernel<F>(
    future: F,
    caller: &Cancellation,
    kernel: &KernelCancellation,
) -> Result<F::Output, LuaHostError>
where
    F: Future,
{
    let mut future = Box::pin(future);
    let mut caller_wait = Box::pin(caller.cancelled());
    let mut kernel_wait = Box::pin(kernel.cancelled());
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(()) = caller_wait.as_mut().poll(&mut context) {
            return Err(cancelled("the host operation was cancelled"));
        }
        if let Poll::Ready(()) = kernel_wait.as_mut().poll(&mut context) {
            return Err(cancelled("the capability authority was revoked"));
        }
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Ok(output);
        }
        std::thread::park();
    }
}

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use freya_lua_host::{HostLogLevel, HostLogRecord};

    #[test]
    fn runtime_storage_errors_map_to_stable_lua_host_codes_with_recovery() {
        let unavailable = storage_lua_error(RuntimeError::new(
            RuntimeErrorCode::StorageUnavailable,
            "no storage backend is configured",
        ));
        assert_eq!(unavailable.code(), LuaHostErrorCode::StorageUnavailable);

        let rejected = storage_lua_error(RuntimeError::new(
            RuntimeErrorCode::StorageRejected,
            "[STORAGE_INVALID_KEY] the storage key or prefix is invalid during storage write",
        ));
        assert_eq!(rejected.code(), LuaHostErrorCode::StorageRejected);
        assert!(rejected.message().contains("STORAGE_INVALID_KEY"));

        let failed = storage_lua_error(RuntimeError::new(
            RuntimeErrorCode::StorageFailed,
            "[STORAGE_INVALID_DATA] persisted storage data is invalid during storage list",
        ));
        assert_eq!(failed.code(), LuaHostErrorCode::StorageFailed);

        let cancelled = storage_lua_error(RuntimeError::new(
            RuntimeErrorCode::Cancelled,
            "the storage operation was cancelled",
        ));
        assert_eq!(cancelled.code(), LuaHostErrorCode::Cancelled);

        let undeclared = storage_capability_rejected(
            RuntimeError::new(
                RuntimeErrorCode::CapabilityUndeclared,
                "the capability `storage` was not declared by this caller",
            ),
            StorageScope::Instance,
        );
        assert_eq!(undeclared.code(), LuaHostErrorCode::StorageRejected);
        assert!(undeclared.message().contains("CAPABILITY_UNDECLARED"));
        assert!(undeclared.message().contains("Storage(instance)"));
        assert!(undeclared.message().contains("recovery"));

        let revoked = storage_capability_rejected(
            RuntimeError::new(
                RuntimeErrorCode::CapabilityRevoked,
                "the capability subject has been revoked",
            ),
            StorageScope::App,
        );
        assert_eq!(revoked.code(), LuaHostErrorCode::StorageRejected);
        assert!(revoked.message().contains("CAPABILITY_REVOKED"));
        assert!(revoked.message().contains("fresh host approval"));
    }

    #[test]
    fn runtime_network_and_process_errors_map_to_stable_lua_host_codes_with_recovery() {
        let unavailable = network_lua_error(RuntimeError::new(
            RuntimeErrorCode::NetworkUnavailable,
            "[NETWORK_UNAVAILABLE] no backend",
        ));
        assert_eq!(unavailable.code(), LuaHostErrorCode::NetworkUnavailable);
        let rejected = network_lua_error(RuntimeError::new(
            RuntimeErrorCode::NetworkRejected,
            "[NETWORK_HOST_DENIED] denied",
        ));
        assert_eq!(rejected.code(), LuaHostErrorCode::NetworkRejected);
        assert!(rejected.message().contains("NETWORK_HOST_DENIED"));
        let failed = network_lua_error(RuntimeError::new(
            RuntimeErrorCode::NetworkFailed,
            "[NETWORK_TIMEOUT] timeout",
        ));
        assert_eq!(failed.code(), LuaHostErrorCode::NetworkFailed);
        let cancelled =
            network_lua_error(RuntimeError::new(RuntimeErrorCode::Cancelled, "cancelled"));
        assert_eq!(cancelled.code(), LuaHostErrorCode::Cancelled);
        let host = match crate::capability::NetworkHost::new("api.example.com") {
            Ok(host) => host,
            Err(error) => panic!("valid host rejected: {error}"),
        };
        let undeclared = network_capability_rejected(
            RuntimeError::new(
                RuntimeErrorCode::CapabilityUndeclared,
                "the capability `network` was not declared",
            ),
            &host,
        );
        assert_eq!(undeclared.code(), LuaHostErrorCode::NetworkRejected);
        assert!(undeclared.message().contains("CAPABILITY_UNDECLARED"));
        assert!(undeclared.message().contains("Network(api.example.com)"));
        assert!(undeclared.message().contains("recovery"));

        let process_unavailable = process_lua_error(RuntimeError::new(
            RuntimeErrorCode::ProcessUnavailable,
            "[PROCESS_UNAVAILABLE] no backend",
        ));
        assert_eq!(
            process_unavailable.code(),
            LuaHostErrorCode::ProcessUnavailable
        );
        let protocol = process_protocol_error(ProcessErrorCode::SandboxUnavailable);
        assert_eq!(protocol.code(), LuaHostErrorCode::ProcessUnavailable);
        assert!(protocol.message().contains("PROCESS_SANDBOX_UNAVAILABLE"));
        let process_rejected = process_capability_rejected(RuntimeError::new(
            RuntimeErrorCode::CapabilityDenied,
            "the capability `process` was not approved",
        ));
        assert_eq!(process_rejected.code(), LuaHostErrorCode::ProcessRejected);
        assert!(process_rejected.message().contains("CAPABILITY_DENIED"));
        assert!(process_rejected
            .message()
            .contains("CapabilityGrant::Process"));
    }

    #[test]
    fn runtime_run_input_errors_map_to_stable_lua_host_codes() {
        let rejected = run_input_error(RuntimeError::new(
            RuntimeErrorCode::RunInputRejected,
            "run freya.run.1 is not active",
        ));
        assert_eq!(rejected.code(), LuaHostErrorCode::RunInputRejected);
        assert!(rejected.message().contains("RUN_INPUT_REJECTED"));
        assert!(rejected.message().contains("run freya.run.1 is not active"));

        let cancelled = run_input_error(RuntimeError::new(
            RuntimeErrorCode::Cancelled,
            "the caller context is cancelled",
        ));
        assert_eq!(cancelled.code(), LuaHostErrorCode::Cancelled);

        let other = run_input_error(RuntimeError::new(RuntimeErrorCode::LuaFailed, "unexpected"));
        assert_eq!(other.code(), LuaHostErrorCode::HostFailed);
    }

    #[test]
    fn runtime_interaction_errors_map_to_stable_lua_host_codes() {
        let rejected = interaction_error(RuntimeError::new(
            RuntimeErrorCode::InteractionRejected,
            "the pending interaction table is full",
        ));
        assert_eq!(rejected.code(), LuaHostErrorCode::InteractionRejected);
        assert!(rejected.message().contains("INTERACTION_REJECTED"));

        let invalid = interaction_error(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            "an interaction title must be 1 to 256 UTF-8 bytes",
        ));
        assert_eq!(invalid.code(), LuaHostErrorCode::InteractionRejected);

        let cancelled = interaction_error(RuntimeError::new(
            RuntimeErrorCode::InteractionCancelled,
            "the owning run ended before the interaction was answered",
        ));
        assert_eq!(cancelled.code(), LuaHostErrorCode::InteractionCancelled);
        assert!(cancelled.message().contains("INTERACTION_CANCELLED"));

        let context_cancelled = interaction_error(RuntimeError::new(
            RuntimeErrorCode::Cancelled,
            "the caller context is cancelled",
        ));
        assert_eq!(context_cancelled.code(), LuaHostErrorCode::Cancelled);

        let other = interaction_error(RuntimeError::new(RuntimeErrorCode::LuaFailed, "unexpected"));
        assert_eq!(other.code(), LuaHostErrorCode::HostFailed);
    }

    #[test]
    fn runtime_log_errors_map_to_stable_lua_host_codes_without_leaking_content() {
        let full = log_error(RuntimeError::new(
            RuntimeErrorCode::LogFull,
            "the bounded runtime log sink is full",
        ));
        assert_eq!(full.code(), LuaHostErrorCode::QueueFull);
        assert!(full.message().contains("LOG_FULL"));
        assert!(full.message().contains("full"));

        let rejected = log_error(RuntimeError::new(
            RuntimeErrorCode::LogRejected,
            "the caller binding is not live",
        ));
        assert_eq!(rejected.code(), LuaHostErrorCode::HostFailed);
        assert!(rejected.message().contains("LOG_REJECTED"));

        let cancelled = log_error(RuntimeError::new(
            RuntimeErrorCode::Cancelled,
            "the log call was cancelled",
        ));
        assert_eq!(cancelled.code(), LuaHostErrorCode::Cancelled);

        let other = log_error(RuntimeError::new(RuntimeErrorCode::LuaFailed, "unexpected"));
        assert_eq!(other.code(), LuaHostErrorCode::HostFailed);
    }

    #[test]
    fn a_dispatcher_whose_runtime_dropped_reports_host_unavailable() {
        let dispatcher = RuntimeDispatcher { state: Weak::new() };
        let context = CallContext::new();

        let generated = match dispatcher.generate(HostLlmRequest::new("hello"), &context) {
            Ok(_) => panic!("a dispatcher without a runtime must not generate"),
            Err(error) => error,
        };
        assert_eq!(generated.code(), LuaHostErrorCode::HostUnavailable);

        let invoked = match dispatcher.invoke_tool("search", &HostValue::Null, &context) {
            Ok(_) => panic!("a dispatcher without a runtime must not invoke a tool"),
            Err(error) => error,
        };
        assert_eq!(invoked.code(), LuaHostErrorCode::HostUnavailable);

        let invalidated = match dispatcher.invalidate_ui("chat.main", &context) {
            Ok(()) => panic!("a dispatcher without a runtime must not invalidate a view"),
            Err(error) => error,
        };
        assert_eq!(invalidated.code(), LuaHostErrorCode::HostUnavailable);

        let input = match dispatcher.take_run_input(&context) {
            Ok(_) => panic!("a dispatcher without a runtime must not take run input"),
            Err(error) => error,
        };
        assert_eq!(input.code(), LuaHostErrorCode::HostUnavailable);

        let record = HostLogRecord {
            level: HostLogLevel::Info,
            message: "hello".to_owned(),
            fields: BTreeMap::new(),
        };
        let logged = match dispatcher.log(&record, &context) {
            Ok(()) => panic!("a dispatcher without a runtime must not record logs"),
            Err(error) => error,
        };
        assert_eq!(logged.code(), LuaHostErrorCode::HostUnavailable);

        let network = match dispatcher.network_request(
            HostNetworkRequest {
                host: "api.example.com".to_owned(),
                payload: b"hello".to_vec(),
                timeout: None,
            },
            &context,
        ) {
            Ok(_) => panic!("a dispatcher without a runtime must not request the network"),
            Err(error) => error,
        };
        assert_eq!(network.code(), LuaHostErrorCode::HostUnavailable);

        let process = match dispatcher.process_run(
            HostProcessRequest {
                program: "tool.echo".to_owned(),
                args: Vec::new(),
                timeout: None,
                sandbox: HostProcessSandbox::HostPolicyOnly,
            },
            &context,
        ) {
            Ok(_) => panic!("a dispatcher without a runtime must not run a process"),
            Err(error) => error,
        };
        assert_eq!(process.code(), LuaHostErrorCode::HostUnavailable);
    }
}
