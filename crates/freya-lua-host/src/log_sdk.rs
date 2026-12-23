//! The immutable `freya.log` Lua SDK.
//!
//! The module exposes a closed set of level functions. Every call validates
//! the bounded message and field map, attaches the Rust-owned [`CallContext`]
//! from the active realm invocation and dispatches one [`HostLogRecord`]
//! through [`HostDispatcher::log`]. Lua code cannot supply or override caller
//! identity: the record carries only Lua-provided content and the context is
//! read from the realm's active invocation state.
//!
//! [`CallContext`]: crate::CallContext

use std::collections::BTreeMap;
use std::sync::Arc;

use mlua::{Lua, Table, Value};

use crate::bridge::{HostLogLevel, HostLogRecord};
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;
use crate::value::{from_lua, HostValue, ValueLimits};

const LEVELS: [(&str, HostLogLevel); 4] = [
    ("debug", HostLogLevel::Debug),
    ("info", HostLogLevel::Info),
    ("warn", HostLogLevel::Warn),
    ("error", HostLogLevel::Error),
];

/// Installs the immutable `freya.log` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let backing = lua.create_table().map_err(sdk_internal)?;
    for (name, level) in LEVELS {
        let level_state = Arc::clone(state);
        let function = lua
            .create_function(move |_lua, (message, fields): (Value, Value)| {
                log(&level_state, level, message, fields).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?;
        backing.set(name, function).map_err(sdk_internal)?;
    }
    crate::async_sdk::immutable_table(lua, backing, "freya.log")
}

fn log(
    state: &Arc<SdkState>,
    level: HostLogLevel,
    message: Value,
    fields: Value,
) -> Result<(), LuaHostError> {
    let context = state.current_context().ok_or_else(|| {
        LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "no host call context is attached to this Lua invocation",
        )
    })?;
    if context.is_cancelled() {
        return Err(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the log call was cancelled before dispatch",
        ));
    }
    let message = parse_message(message, &state.value_limits)?;
    let fields = parse_fields(fields, &state.value_limits)?;
    let record = HostLogRecord {
        level,
        message,
        fields,
    };
    state.dispatcher.log(&record, &context)?;
    if context.is_cancelled() {
        return Err(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the log call finished after cancellation",
        ));
    }
    Ok(())
}

fn parse_message(value: Value, limits: &ValueLimits) -> Result<String, LuaHostError> {
    match value {
        Value::String(value) => {
            let text = value.to_str().map_err(|error| {
                LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!("the log message is not valid UTF-8: {error}"),
                )
            })?;
            if text.len() > limits.max_string_bytes {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("the log message exceeded {} bytes", limits.max_string_bytes),
                ));
            }
            Ok(text.to_string())
        }
        other => Err(LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            format!(
                "the log message must be a string, got a Lua {}",
                other.type_name()
            ),
        )),
    }
}

fn parse_fields(
    value: Value,
    limits: &ValueLimits,
) -> Result<BTreeMap<String, HostValue>, LuaHostError> {
    match value {
        Value::Nil => Ok(BTreeMap::new()),
        Value::Table(_) => match from_lua(value, limits)? {
            HostValue::Map(fields) => Ok(fields),
            _ => Err(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                "log fields must be a map with string keys",
            )),
        },
        other => Err(LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            format!(
                "log fields must be a table, got a Lua {}",
                other.type_name()
            ),
        )),
    }
}

fn sdk_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the freya.log SDK failed: {error}"),
    )
}
