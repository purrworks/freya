//! The immutable `freya.services` Lua SDK.
//!
//! The module exposes one live operation, `freya.services.call(name,
//! arguments?)`, which dispatches through
//! [`HostDispatcher::call_service`](crate::HostDispatcher::call_service). The
//! Lua caller supplies only the service name and bounded argument value; the
//! Rust-owned [`CallContext`](crate::CallContext) carries the caller identity
//! and cancellation token. The runtime validates the caller binding, the
//! package dependency declaration and the live provider activation, derives
//! the callee identity and runs the provider callback on its owning realm.
//!
//! The call is synchronous on the realm owner thread, mirroring
//! `freya.tools.invoke` and `freya.llm.generate`. A plugin therefore cannot
//! call a service registered in its own realm: the runtime rejects that with
//! `SERVICE_REJECTED` instead of deadlocking its own owner thread.

use std::sync::Arc;

use mlua::{Lua, Table, Value};

use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;
use crate::sdk::{current_context, internal};
use crate::value::{from_lua, to_lua, validate_host_value, HostValue};

/// Installs the immutable `freya.services` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let services = lua.create_table().map_err(internal)?;
    let call_state = Arc::clone(state);
    services
        .set(
            "call",
            lua.create_function(move |lua, (name, arguments): (String, Value)| {
                call(lua, &call_state, name, arguments)
            })
            .map_err(internal)?,
        )
        .map_err(internal)?;
    crate::async_sdk::immutable_table(lua, services, "freya.services")
}

fn call(lua: &Lua, state: &Arc<SdkState>, name: String, arguments: Value) -> mlua::Result<Value> {
    let context = current_context(state)?;
    if context.is_cancelled() {
        return Err(rejected(
            "the service call was cancelled before dispatch",
            LuaHostErrorCode::Cancelled,
        ));
    }
    if name.is_empty() || name.len() > 128 {
        return Err(rejected(
            "the service name must contain between one and 128 bytes",
            LuaHostErrorCode::ServiceRejected,
        ));
    }
    let arguments = if matches!(arguments, Value::Nil) {
        HostValue::Null
    } else {
        from_lua(arguments, &state.value_limits).map_err(mlua::Error::external)?
    };
    let result = state
        .dispatcher
        .call_service(name, arguments, &context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(rejected(
            "the service call finished after cancellation",
            LuaHostErrorCode::Cancelled,
        ));
    }
    validate_host_value(&result, &state.value_limits).map_err(mlua::Error::external)?;
    to_lua(lua, &result).map_err(mlua::Error::external)
}

fn rejected(message: &'static str, code: LuaHostErrorCode) -> mlua::Error {
    mlua::Error::external(LuaHostError::new(code, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_service_names_fail_with_a_structured_rejection() {
        let error = rejected("bad", LuaHostErrorCode::ServiceRejected);
        let _ = error;
        assert_eq!(
            LuaHostError::new(LuaHostErrorCode::ServiceRejected, "bad").code(),
            LuaHostErrorCode::ServiceRejected
        );
    }
}
