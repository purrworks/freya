//! The immutable `freya.hooks` Lua SDK.
//!
//! The module exposes one staged operation, `freya.hooks.register`, accepted
//! only while the package entry chunk loads, and one live operation,
//! `freya.hooks.invoke(name, mode, payload?)`, which invokes a hook chain
//! through [`HostDispatcher::invoke_backend_hook`](crate::HostDispatcher::invoke_backend_hook)
//! with the Rust-owned caller identity. Backend hooks are host-invoked
//! extension points, not agent-loop policy: a descriptor names the hook, picks
//! one closed mode (`observe`, `transform` or `intercept`) and an optional
//! deterministic priority. Unknown fields, malformed names or modes, duplicate
//! `(name, mode)` registrations in one activation and out-of-range priorities
//! fail closed with `REGISTRATION_INVALID`; a call after the entry finished
//! fails with `REGISTRATION_CLOSED`.
//!
//! The host never builds a default loop or selects hook names here. The
//! runtime later invokes matching active registrations in deterministic order
//! on each callback's owning realm owner thread.

use std::sync::Arc;

use mlua::{Function, Lua, Table, Value};

use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::prompt_sdk::{parse_priority, validate_priority};
use crate::realm::SdkState;
use crate::registration::{LuaBackendHookMode, LuaBackendHookRegistration};
use crate::sdk::{
    current_context, internal, register_callback, registration_invalid, required_function,
    validate_name, with_batch,
};
use crate::value::{from_lua, to_lua, validate_host_value, HostValue};

/// Installs the immutable `freya.hooks` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let hooks = lua.create_table().map_err(internal)?;
    let hooks_state = Arc::clone(state);
    hooks
        .set(
            "register",
            lua.create_function(move |lua, (definition, callback): (Value, Value)| {
                let definition = required_table(definition, "backend hook definition")?;
                let callback = required_function(callback, "backend hook callback")?;
                register_backend_hook(lua, &hooks_state, definition, callback)
            })
            .map_err(internal)?,
        )
        .map_err(internal)?;
    let invoke_state = Arc::clone(state);
    hooks
        .set(
            "invoke",
            lua.create_function(move |lua, (name, mode, payload): (String, String, Value)| {
                invoke(lua, &invoke_state, name, mode, payload)
            })
            .map_err(internal)?,
        )
        .map_err(internal)?;
    crate::async_sdk::immutable_table(lua, hooks, "freya.hooks")
}

fn invoke(
    lua: &Lua,
    state: &Arc<SdkState>,
    name: String,
    mode: String,
    payload: Value,
) -> mlua::Result<Value> {
    let context = current_context(state)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the backend hook invocation was cancelled before dispatch",
        )));
    }
    if name.is_empty() || name.len() > 128 {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::ExtensionRejected,
            "the backend hook name must contain between one and 128 bytes",
        )));
    }
    let mode = LuaBackendHookMode::parse(&mode).ok_or_else(|| {
        mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            format!("the backend hook mode `{mode}` is not one of observe, transform or intercept"),
        ))
    })?;
    let payload = if matches!(payload, Value::Nil) {
        HostValue::Null
    } else {
        from_lua(payload, &state.value_limits).map_err(mlua::Error::external)?
    };
    let result = state
        .dispatcher
        .invoke_backend_hook(name, mode, payload, &context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the backend hook invocation finished after cancellation",
        )));
    }
    validate_host_value(&result, &state.value_limits).map_err(mlua::Error::external)?;
    to_lua(lua, &result).map_err(mlua::Error::external)
}

fn register_backend_hook(
    lua: &Lua,
    state: &Arc<SdkState>,
    definition: Table,
    callback: Function,
) -> mlua::Result<()> {
    let mut name: Option<String> = None;
    let mut mode: Option<LuaBackendHookMode> = None;
    let mut priority: Option<i64> = None;
    for pair in definition.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|error| {
            registration_invalid(format!(
                "reading the backend hook definition failed: {error}"
            ))
        })?;
        let key = match key {
            Value::String(key) => key.to_str().map_err(|error| {
                registration_invalid(format!(
                    "a backend hook field name is not valid UTF-8: {error}"
                ))
            })?,
            other => {
                return Err(registration_invalid(format!(
                    "backend hook field names must be strings, got a Lua {}",
                    other.type_name()
                )))
            }
        };
        match key.as_ref() {
            "name" => {
                name =
                    Some(match value {
                        Value::String(value) => value
                            .to_str()
                            .map(|text| text.to_string())
                            .map_err(|error| {
                                registration_invalid(format!(
                                    "the backend hook name is not valid UTF-8: {error}"
                                ))
                            })?,
                        other => {
                            return Err(registration_invalid(format!(
                                "the backend hook name must be a string, got a Lua {}",
                                other.type_name()
                            )))
                        }
                    });
            }
            "mode" => mode = Some(parse_mode(value)?),
            "priority" => priority = Some(parse_priority(value)?),
            other => {
                return Err(registration_invalid(format!(
                "unknown backend hook field `{other}`; allowed fields are name, mode and priority"
            )))
            }
        }
    }
    let name = name.ok_or_else(|| registration_invalid("a backend hook requires a name"))?;
    validate_name(&name, "backend hook name")?;
    let mode = mode.unwrap_or(LuaBackendHookMode::Observe);
    let priority = priority.unwrap_or(0);
    validate_priority(priority)?;
    with_batch(state, |batch| {
        if batch
            .hooks
            .iter()
            .any(|hook| hook.name == name && hook.mode == mode)
        {
            return Err(registration_invalid(format!(
                "the backend hook `{name}` with mode `{}` is already registered in this load",
                mode.as_str()
            )));
        }
        let callback = register_callback(lua, state, callback)?;
        batch.hooks.push(LuaBackendHookRegistration {
            name,
            mode,
            priority,
            callback,
        });
        Ok(())
    })
}

fn parse_mode(value: Value) -> mlua::Result<LuaBackendHookMode> {
    match value {
        Value::String(value) => {
            let text = value.to_str().map_err(|error| {
                registration_invalid(format!("the backend hook mode is not valid UTF-8: {error}"))
            })?;
            LuaBackendHookMode::parse(text.as_ref()).ok_or_else(|| {
                registration_invalid(format!(
                    "the backend hook mode `{text}` is not one of observe, transform or intercept"
                ))
            })
        }
        other => Err(registration_invalid(format!(
            "the backend hook mode must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn required_table(value: Value, what: &str) -> mlua::Result<Table> {
    match value {
        Value::Table(table) => Ok(table),
        other => Err(registration_invalid(format!(
            "the {what} must be a table, got a Lua {}",
            other.type_name()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registration::MAX_REGISTRATION_PRIORITY;

    #[test]
    fn the_hook_mode_vocabulary_is_closed() {
        assert_eq!(
            LuaBackendHookMode::parse("observe"),
            Some(LuaBackendHookMode::Observe)
        );
        assert_eq!(
            LuaBackendHookMode::parse("transform"),
            Some(LuaBackendHookMode::Transform)
        );
        assert_eq!(
            LuaBackendHookMode::parse("intercept"),
            Some(LuaBackendHookMode::Intercept)
        );
        assert_eq!(LuaBackendHookMode::parse("notify"), None);
        assert_eq!(MAX_REGISTRATION_PRIORITY, 1_000_000);
    }
}
