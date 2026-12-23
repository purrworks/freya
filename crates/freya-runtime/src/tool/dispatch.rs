//! Guarded tool dispatch shared by the Lua host seam and `RuntimeHandle`.
//!
//! A tool call is prepared synchronously in a fixed fail-closed order:
//!
//! 1. the runtime-resolved caller subject must hold a host-approved
//!    [`CapabilityRequest::ToolCall`](crate::CapabilityRequest::ToolCall) grant
//!    in the runtime's Host Capability Broker;
//! 2. the requested name must resolve to the same active, source-listed Lua
//!    tool in both the instance's purr-kit registry and its `LuaToolSource`;
//! 3. the tool's declared `ToolDefinition.input_schema` must parse in the
//!    closed schema subset and the argument object must validate against it.
//!
//! Only after all three checks succeed does the purr-kit registry execute the
//! tool with an empty `CapSet`: broker-mediated Lua tools never receive a
//! direct purr-kit `Binding` or capability slots. Broker checks and schema
//! validation hold no lock across an await and never call Lua. Host/lifecycle
//! failures (stopped instance, closed scope, caller cancellation) stay distinct
//! from model-facing tool failures (unknown tool, denied grant, invalid
//! arguments, tool execution error) with stable [`RuntimeErrorCode`] and
//! [`LuaHostErrorCode`] spellings.

use freya_kernel::PluginId;
use freya_lua_host::{CallContext, HostValue, LuaHostError, LuaHostErrorCode, ValueLimits};
use purr_kit::message::{Content, ToolArguments, ToolDefinition, ToolName};
use purr_kit::tool::CapSet;
use purr_kit::{Error as PurrError, ErrorKind};

use crate::capability::{CapabilityRequest, CapabilitySubject};
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::runtime::{AppInstance, RuntimeState};
use crate::tool::schema::ToolInputSchema;

/// One tool call that passed broker authorization, active-tool lookup and
/// input-schema validation and may now run through the purr-kit registry.
pub(crate) struct PreparedToolCall {
    pub(crate) instance: std::sync::Arc<AppInstance>,
    pub(crate) tool: ToolName,
    pub(crate) arguments: ToolArguments,
    pub(crate) owner_plugin: Option<PluginId>,
}

/// Why a tool call was rejected before any Lua callback ran.
pub(crate) enum GuardFailure {
    /// The broker denied the caller's `ToolCall` request with a stable code.
    Capability(RuntimeError),
    /// The requested tool name is not a valid purr-kit tool name.
    InvalidName(String),
    /// No active, source-listed Lua tool matches the requested name.
    NotFound(String),
    /// The argument object does not satisfy the tool input schema.
    InvalidArguments(String),
    /// The registered tool's input schema is malformed or unsupported.
    InvalidSchema(String),
    /// Invoking the tool from the calling thread would reenter the tool's own
    /// Lua realm, so the callback never runs.
    Reentrant(String),
}

/// Runs every pre-dispatch guard for one tool call.
///
/// The checks are fail-closed and synchronous: the broker lock is released
/// before this returns and no Lua callback has run yet.
pub(crate) fn prepare_tool_call(
    state: &RuntimeState,
    instance: &std::sync::Arc<AppInstance>,
    subject: &CapabilitySubject,
    name: &str,
    arguments: &HostValue,
) -> Result<PreparedToolCall, GuardFailure> {
    state
        .capabilities
        .check(subject, &CapabilityRequest::ToolCall)
        .map_err(GuardFailure::Capability)?;
    let tool = ToolName::new(name).map_err(|error| {
        GuardFailure::InvalidName(format!("the tool name `{name}` is invalid: {error}"))
    })?;
    let definition = resolve_listed_definition(instance, &tool)?;
    let schema = ToolInputSchema::parse(&definition.input_schema).map_err(|error| {
        GuardFailure::InvalidSchema(format!(
            "the tool `{tool}` has an unsupported or malformed input_schema: {error}; recovery: register the tool with a schema in the supported closed subset"
        ))
    })?;
    let json = arguments.to_json();
    if !json.is_object() {
        return Err(GuardFailure::InvalidArguments(format!(
            "invalid arguments for tool `{tool}` at `$`: tool arguments must be a JSON object; recovery: pass an object matching the tool input_schema"
        )));
    }
    schema.validate(&json).map_err(|error| {
        GuardFailure::InvalidArguments(format!(
            "invalid arguments for tool `{tool}`: {error}; recovery: pass an object matching the required properties and value types declared by the tool input_schema"
        ))
    })?;
    if instance.tool_source.would_reenter(&tool) {
        return Err(GuardFailure::Reentrant(format!(
            "the tool `{tool}` cannot be invoked reentrantly from its own realm"
        )));
    }
    let text = serde_json::to_string(&json).map_err(|error| {
        GuardFailure::InvalidArguments(format!(
            "tool arguments for `{tool}` could not be encoded as JSON: {error}"
        ))
    })?;
    let arguments = ToolArguments::new(&text).map_err(|error| {
        GuardFailure::InvalidArguments(format!(
            "tool arguments for `{tool}` are invalid: {error}; recovery: pass a JSON object matching the tool input_schema"
        ))
    })?;
    let owner_plugin = instance.tool_source.owner_plugin(&tool);
    Ok(PreparedToolCall {
        instance: std::sync::Arc::clone(instance),
        tool,
        arguments,
        owner_plugin,
    })
}

fn resolve_listed_definition(
    instance: &AppInstance,
    tool: &ToolName,
) -> Result<ToolDefinition, GuardFailure> {
    let registered = instance
        .registry
        .definitions()
        .into_iter()
        .find(|definition| definition.name == *tool);
    let listed = instance
        .tool_source
        .definitions()
        .into_iter()
        .find(|definition| definition.name == *tool);
    match (registered, listed) {
        (Some(registered), Some(listed)) if registered == listed => Ok(registered),
        (Some(_), Some(_)) => Err(GuardFailure::NotFound(format!(
            "the tool `{tool}` is not consistent between the app instance registry and its active Lua tool source; recovery: refresh the registry and retry"
        ))),
        _ => Err(GuardFailure::NotFound(format!(
            "the tool `{tool}` is not registered or active in app instance {}; recovery: call tool_definitions for the active tool names",
            instance.id
        ))),
    }
}

/// Executes one prepared broker-mediated tool call with an empty purr-kit
/// capability set.
///
/// A source-listed Lua tool is broker-mediated: it never receives a direct
/// purr-kit `Binding` or static capability slots, so the registry call carries
/// no capabilities at all.
pub(crate) async fn call_registered(prepared: &PreparedToolCall) -> Result<Content, PurrError> {
    let capabilities = CapSet::new();
    prepared
        .instance
        .registry
        .call(&prepared.tool, &capabilities.view(), &prepared.arguments)
        .await
}

/// Maps one pre-dispatch guard failure into the Lua host seam error.
pub(crate) fn lua_guard_error(failure: GuardFailure) -> LuaHostError {
    match failure {
        GuardFailure::Capability(error) => {
            let code = error.code();
            LuaHostError::new(
                LuaHostErrorCode::ToolDenied,
                format!(
                    "[{code}] {}; recovery: {}",
                    error.message(),
                    capability_recovery(code)
                ),
            )
        }
        GuardFailure::InvalidName(message) => {
            LuaHostError::new(LuaHostErrorCode::ValueInvalid, message)
        }
        GuardFailure::NotFound(message) => {
            LuaHostError::new(LuaHostErrorCode::ToolNotFound, message)
        }
        GuardFailure::InvalidArguments(message) => {
            LuaHostError::new(LuaHostErrorCode::ToolInvalidArguments, message)
        }
        GuardFailure::InvalidSchema(message) => {
            LuaHostError::new(LuaHostErrorCode::ToolFailed, message)
        }
        GuardFailure::Reentrant(message) => {
            LuaHostError::new(LuaHostErrorCode::ToolFailed, message)
        }
    }
}

/// Maps one pre-dispatch guard failure into the host-facing runtime error.
pub(crate) fn runtime_guard_error(failure: GuardFailure) -> RuntimeError {
    match failure {
        GuardFailure::Capability(error) => {
            let code = error.code();
            RuntimeError::new(
                code,
                format!(
                    "{}; recovery: {}",
                    error.message(),
                    capability_recovery(code)
                ),
            )
        }
        GuardFailure::InvalidName(message) => {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, message)
        }
        GuardFailure::NotFound(message) => RuntimeError::new(RuntimeErrorCode::ToolFailed, message),
        GuardFailure::InvalidArguments(message) => {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, message)
        }
        GuardFailure::InvalidSchema(message) => {
            RuntimeError::new(RuntimeErrorCode::ToolFailed, message)
        }
        GuardFailure::Reentrant(message) => {
            RuntimeError::new(RuntimeErrorCode::ToolFailed, message)
        }
    }
}

/// Maps one purr-kit execution failure into the Lua host seam error while
/// keeping host/lifecycle failures distinct from tool failures.
pub(crate) fn lua_execution_error(
    instance: &AppInstance,
    context: &CallContext,
    error: PurrError,
) -> LuaHostError {
    if context.is_cancelled() {
        return LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the tool call was cancelled before its result was returned",
        );
    }
    if instance.is_stopped() || instance.scope.is_closed() {
        return LuaHostError::new(
            LuaHostErrorCode::RealmClosed,
            "the app instance stopped while the tool call was running",
        );
    }
    let code = match error.kind {
        ErrorKind::Invalid => LuaHostErrorCode::ToolInvalidArguments,
        ErrorKind::Denied => LuaHostErrorCode::ToolDenied,
        ErrorKind::NotFound => LuaHostErrorCode::ToolNotFound,
        _ => LuaHostErrorCode::ToolFailed,
    };
    let recovery = match code {
        LuaHostErrorCode::ToolInvalidArguments => {
            "; recovery: correct the arguments to match the tool input_schema"
        }
        LuaHostErrorCode::ToolDenied => {
            "; recovery: the tool refused this call under its own policy"
        }
        LuaHostErrorCode::ToolNotFound => {
            "; recovery: the tool is no longer active; refresh the tool listing"
        }
        _ => "; recovery: inspect the tool failure and adjust the call or tool policy",
    };
    LuaHostError::new(code, format!("the tool call failed: {error}{recovery}"))
}

/// Maps one purr-kit execution failure into the host-facing runtime error.
pub(crate) fn runtime_execution_error(
    instance: &AppInstance,
    context: &CallContext,
    error: PurrError,
) -> RuntimeError {
    if context.is_cancelled() {
        return RuntimeError::new(
            RuntimeErrorCode::Cancelled,
            "the tool call was cancelled before its result was returned",
        );
    }
    if instance.is_stopped() || instance.scope.is_closed() {
        return RuntimeError::new(
            RuntimeErrorCode::InstanceStopped,
            format!(
                "app instance {} stopped while the tool call was running",
                instance.id
            ),
        );
    }
    let code = match error.kind {
        ErrorKind::Invalid => RuntimeErrorCode::InvalidArgument,
        ErrorKind::Denied => RuntimeErrorCode::ToolDenied,
        _ => RuntimeErrorCode::ToolFailed,
    };
    RuntimeError::new(
        code,
        format!(
            "the tool call failed: {error}; recovery: inspect the tool failure and adjust the call or tool policy"
        ),
    )
}

fn capability_recovery(code: RuntimeErrorCode) -> &'static str {
    match code {
        RuntimeErrorCode::CapabilityUndeclared => {
            "declare CapabilityRequest::ToolCall for this plugin activation and have the host approve CapabilityGrant::ToolCall"
        }
        RuntimeErrorCode::CapabilityDenied => {
            "have the host approve CapabilityGrant::ToolCall for this plugin activation"
        }
        RuntimeErrorCode::CapabilityRevoked => {
            "the activation authority was revoked; reload the package and obtain a fresh host approval"
        }
        _ => "obtain a host-approved ToolCall capability for this plugin activation",
    }
}

/// Maps one purr-kit tool execution failure into the durable result payload.
///
/// The envelope is the runtime tool result shape documented by the durable
/// recording hooks: a flat map with `ok = false`, a stable uppercase code and
/// the execution error message. The payload is recorded only after purr-kit
/// actually attempted execution; pre-dispatch guard failures never produce a
/// tool call or result fact.
pub(crate) fn execution_failure_payload(error: &PurrError) -> HostValue {
    let code = match error.kind {
        ErrorKind::Invalid => "TOOL_INVALID_ARGUMENTS",
        ErrorKind::Denied => "TOOL_DENIED",
        ErrorKind::NotFound => "TOOL_NOT_FOUND",
        _ => "TOOL_FAILED",
    };
    crate::durable::tool_failure_payload(code, &error.to_string())
}

/// Converts one purr-kit tool result into a bounded [`HostValue`].
pub(crate) fn content_to_value(content: &Content, limits: &ValueLimits) -> HostValue {
    let text = content.as_text();
    match HostValue::from_json_str(&text, limits) {
        Ok(value) => value,
        Err(_) => HostValue::String(text),
    }
}
