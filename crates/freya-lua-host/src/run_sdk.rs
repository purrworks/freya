//! The immutable `freya.run` Lua SDK.
//!
//! The module exposes read-only run identity access and a non-blocking
//! cooperative steer input consumer. Both read the Rust-owned [`CallContext`]
//! attached to the active realm invocation; Lua supplies no identity and
//! cannot forge or change it. `freya.run.take_input` dispatches through
//! [`HostDispatcher::take_run_input`], which must validate that the context
//! carries the owning app instance, run and plugin identities and that the run
//! is still active.
//!
//! [`CallContext`]: crate::CallContext

use std::sync::Arc;

use mlua::{Lua, Table, Value};

use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;
use crate::value::{to_lua, validate_host_value};

/// Installs the immutable `freya.run` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let backing = lua.create_table().map_err(sdk_internal)?;
    let id_state = Arc::clone(state);
    backing
        .set(
            "id",
            lua.create_function(move |lua, ()| {
                run_id(lua, &id_state).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    let input_state = Arc::clone(state);
    backing
        .set(
            "take_input",
            lua.create_function(move |lua, ()| {
                take_input(lua, &input_state).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    crate::async_sdk::immutable_table(lua, backing, "freya.run")
}

fn run_id(lua: &Lua, state: &Arc<SdkState>) -> Result<Value, LuaHostError> {
    let Some(context) = state.current_context() else {
        return Ok(Value::Nil);
    };
    let Some(run_id) = context.run_id() else {
        return Ok(Value::Nil);
    };
    if run_id.len() > state.value_limits.max_string_bytes {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueLimitExceeded,
            format!(
                "the run identity exceeded {} bytes",
                state.value_limits.max_string_bytes
            ),
        ));
    }
    lua.create_string(run_id).map(Value::String).map_err(|_| {
        LuaHostError::new(
            LuaHostErrorCode::Internal,
            "the run identity could not be created in Lua",
        )
    })
}

fn take_input(lua: &Lua, state: &Arc<SdkState>) -> Result<Value, LuaHostError> {
    let context = state.current_context().ok_or_else(no_call_context)?;
    if context.is_cancelled() {
        return Err(cancelled(
            "the run input request was cancelled before dispatch",
        ));
    }
    require_identity(context.run_id(), "a run")?;
    require_identity(context.instance_id(), "an app instance")?;
    require_identity(context.plugin_id(), "a plugin")?;

    let input = state.dispatcher.take_run_input(&context)?;
    if context.is_cancelled() {
        return Err(cancelled(
            "the run input request finished after cancellation",
        ));
    }
    match input {
        Some(value) => {
            validate_host_value(&value, &state.value_limits)?;
            to_lua(lua, &value)
        }
        None => Ok(Value::Nil),
    }
}

fn require_identity(value: Option<&str>, what: &str) -> Result<(), LuaHostError> {
    if value.is_some() {
        return Ok(());
    }
    Err(LuaHostError::new(
        LuaHostErrorCode::RunInputRejected,
        format!("taking run input requires {what} identity in the host call context"),
    ))
}

fn no_call_context() -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::HostUnavailable,
        "no host call context is attached to this Lua invocation",
    )
}

fn cancelled(message: &'static str) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::Cancelled, message)
}

fn sdk_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the freya.run SDK failed: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_presence_is_checked_without_interpreting_the_value() {
        assert!(require_identity(Some("run.1"), "a run").is_ok());
        let error = match require_identity(None, "a run") {
            Ok(()) => panic!("a missing run identity must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::RunInputRejected);
    }

    #[test]
    fn cancelled_errors_have_the_stable_cancelled_code() {
        assert_eq!(cancelled("stopped").code(), LuaHostErrorCode::Cancelled);
        assert_eq!(no_call_context().code(), LuaHostErrorCode::HostUnavailable);
    }
}
