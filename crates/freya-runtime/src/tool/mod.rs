//! Guarded tool invocation and closed argument-schema validation.
//!
//! This module is the single guarded path for tool calls. Both the Lua host
//! seam (`freya.tools.invoke` through
//! [`RuntimeDispatcher`](crate::dispatcher)) and
//! [`RuntimeHandle::invoke_tool`](crate::RuntimeHandle::invoke_tool) prepare a
//! call through the runtime-resolved `CapabilitySubject`, require a
//! host-approved `CapabilityRequest::ToolCall` grant, resolve the active
//! source-listed Lua tool definition, validate arguments against the tool's
//! closed input-schema subset and only then invoke the purr-kit registry with
//! an empty capability set. Direct purr-kit `Binding` tools stay on their own
//! static `CapabilitySlot` whitelist path and are never mixed with this one.

mod dispatch;
mod schema;

#[cfg(test)]
mod tests;

pub(crate) use dispatch::{
    call_registered, content_to_value, execution_failure_payload, lua_execution_error,
    lua_guard_error, prepare_tool_call, runtime_execution_error, runtime_guard_error, GuardFailure,
};
pub(crate) use schema::ToolInputSchema;
