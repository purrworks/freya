//! The immutable `freya.events` Lua SDK.
//!
//! `freya.events.on(name, callback)` keeps its original staged behavior: a
//! notification subscription covering the app instance scope. The scoped
//! operations extend it without weakening it:
//!
//! - `freya.events.subscribe(name, options, callback)` stages one scoped
//!   subscription. The closed options table accepts only `mode` (`notify`,
//!   `transform` or `intercept`, default `notify`) and `scope` (`instance` or
//!   `local`, default `instance`). Unknown fields and unknown keys fail closed
//!   with `REGISTRATION_INVALID`.
//! - `freya.events.emit(name, payload, options)` is an awaitable operation that
//!   may only run inside a tracked `freya.async` task. It validates the closed
//!   `mode` and `scope` options and the bounded payload, records one host
//!   continuation and yields through the private await protocol. The runtime
//!   resolves the concrete kernel scope from the Rust-owned caller identity;
//!   Lua never names a scope id, instance, plugin or generation.
//!
//! The default [`HostDispatcher::emit_event`](crate::HostDispatcher::emit_event)
//! reports `HOST_UNAVAILABLE`; runtime wiring overrides it.

use std::sync::Arc;

use mlua::{Function, Lua, MultiValue, Table, Value};

use crate::async_sdk::{await_pieces, await_start_to_lua, raise_failure_function};
use crate::bridge::HostEventEmission;
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;
use crate::registration::{LuaEventMode, LuaEventRegistration, LuaEventScope};
use crate::sdk::{
    internal, register_callback, registration_invalid, required_function, validate_name, with_batch,
};
use crate::value::from_lua;

const EVENTS_PRELUDE: &str = r#"
return function(internal, marker, raw_yield, pack, unpack)
    return function(name, payload, options)
        local first = pack(internal.emit_start(name, payload, options))
        if not first[1] then
            return unpack(first, 2, first.n)
        end
        local ticket = first[2]
        local outcome = pack(raw_yield(marker, ticket))
        if outcome[1] then
            return unpack(outcome, 2, outcome.n)
        end
        internal.raise_failure(outcome[2])
    end
end
"#;

/// Installs the immutable `freya.events` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let pieces = await_pieces(lua)?;

    let on_backing = lua.create_table().map_err(internal)?;
    let on_state = Arc::clone(state);
    on_backing
        .set(
            "on",
            lua.create_function(move |lua, (name, callback): (String, Function)| {
                validate_name(&name, "event name")?;
                with_batch(&on_state, |batch| {
                    let callback = register_callback(lua, &on_state, callback)?;
                    batch.events.push(LuaEventRegistration {
                        name,
                        mode: LuaEventMode::Notify,
                        scope: LuaEventScope::Instance,
                        callback,
                    });
                    Ok(())
                })
            })
            .map_err(internal)?,
        )
        .map_err(internal)?;

    let subscribe_state = Arc::clone(state);
    on_backing
        .set(
            "subscribe",
            lua.create_function(
                move |lua, (name, options, callback): (Value, Value, Value)| {
                    let name = required_string(name, "event name")?;
                    let callback = required_function(callback, "event callback")?;
                    validate_name(&name, "event name")?;
                    let options = match options {
                        Value::Table(options) => options,
                        other => {
                            return Err(registration_invalid(format!(
                                "the event options must be a table, got a Lua {}",
                                other.type_name()
                            )))
                        }
                    };
                    let (mode, scope) = parse_options(options, invalid_registration)
                        .map_err(mlua::Error::external)?;
                    with_batch(&subscribe_state, |batch| {
                        let callback = register_callback(lua, &subscribe_state, callback)?;
                        batch.events.push(LuaEventRegistration {
                            name,
                            mode,
                            scope,
                            callback,
                        });
                        Ok(())
                    })
                },
            )
            .map_err(internal)?,
        )
        .map_err(internal)?;

    let emit_state = Arc::clone(state);
    let emit_start = lua
        .create_function(
            move |_lua,
                  (name, payload, options): (Value, Value, Value)|
                  -> mlua::Result<MultiValue> {
                let emission = parse_emission(&emit_state, name, payload, options)
                    .map_err(mlua::Error::external)?;
                let start = emit_state
                    .tasks
                    .start_event_emit(&emit_state.dispatcher, emission)
                    .map_err(mlua::Error::external)?;
                await_start_to_lua(start)
            },
        )
        .map_err(internal)?;

    let internal_table = lua.create_table().map_err(internal)?;
    internal_table
        .set("emit_start", emit_start)
        .map_err(internal)?;
    internal_table
        .set("raise_failure", raise_failure_function(lua)?)
        .map_err(internal)?;

    let setup = lua
        .load(EVENTS_PRELUDE)
        .set_name("@freya/events-sdk")
        .eval::<Function>()
        .map_err(internal)?;
    let emit = setup
        .call::<Function>((
            internal_table,
            pieces.marker,
            pieces.raw_yield,
            pieces.pack,
            pieces.unpack,
        ))
        .map_err(internal)?;

    on_backing.set("emit", emit).map_err(internal)?;
    crate::async_sdk::immutable_table(lua, on_backing, "freya.events")
}

/// Parses one awaitable scoped event emission before the task suspends.
fn parse_emission(
    state: &Arc<SdkState>,
    name: Value,
    payload: Value,
    options: Value,
) -> Result<HostEventEmission, LuaHostError> {
    let name = match name {
        Value::String(name) => name
            .to_str()
            .map(|text| text.to_string())
            .map_err(|error| {
                invalid_value(format!("the event name is not valid UTF-8: {error}"))
            })?,
        other => {
            return Err(invalid_value(format!(
                "the event name must be a string, got a Lua {}",
                other.type_name()
            )))
        }
    };
    if name.is_empty() || name.len() > 128 {
        return Err(invalid_value(
            "the event name must contain between one and 128 bytes",
        ));
    }
    let payload = from_lua(payload, &state.value_limits)?;
    let (mode, scope) = match options {
        Value::Nil => (LuaEventMode::Notify, LuaEventScope::Instance),
        Value::Table(options) => parse_options(options, invalid_value)?,
        other => {
            return Err(invalid_value(format!(
                "the event options must be a table, got a Lua {}",
                other.type_name()
            )))
        }
    };
    Ok(HostEventEmission {
        name,
        mode,
        scope,
        payload,
    })
}

fn parse_options(
    options: Table,
    invalid: fn(String) -> LuaHostError,
) -> Result<(LuaEventMode, LuaEventScope), LuaHostError> {
    let mut mode = LuaEventMode::Notify;
    let mut scope = LuaEventScope::Instance;
    for pair in options.pairs::<Value, Value>() {
        let (key, value) =
            pair.map_err(|error| invalid(format!("reading the event options failed: {error}")))?;
        let key = match key {
            Value::String(key) => key.to_str().map_err(|error| {
                invalid(format!("an event option name is not valid UTF-8: {error}"))
            })?,
            other => {
                return Err(invalid(format!(
                    "event option names must be strings, got a Lua {}",
                    other.type_name()
                )))
            }
        };
        match key.as_ref() {
            "mode" => {
                let text = option_text(value, "mode", invalid)?;
                mode = LuaEventMode::parse(&text).ok_or_else(|| {
                    invalid(format!(
                        "the event mode `{text}` is not one of notify, transform or intercept"
                    ))
                })?;
            }
            "scope" => {
                let text = option_text(value, "scope", invalid)?;
                scope = LuaEventScope::parse(&text).ok_or_else(|| {
                    invalid(format!(
                        "the event scope `{text}` is not one of instance or local"
                    ))
                })?;
            }
            other => {
                return Err(invalid(format!(
                    "unknown event option `{other}`; allowed options are mode and scope"
                )))
            }
        }
    }
    Ok((mode, scope))
}

fn option_text(
    value: Value,
    field: &str,
    invalid: fn(String) -> LuaHostError,
) -> Result<String, LuaHostError> {
    match value {
        Value::String(value) => value
            .to_str()
            .map(|text| text.to_string())
            .map_err(|error| invalid(format!("the event {field} is not valid UTF-8: {error}"))),
        other => Err(invalid(format!(
            "the event {field} must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn required_string(value: Value, what: &str) -> mlua::Result<String> {
    match value {
        Value::String(value) => value
            .to_str()
            .map(|text| text.to_string())
            .map_err(|error| {
                registration_invalid(format!("the {what} is not valid UTF-8: {error}"))
            }),
        other => Err(registration_invalid(format!(
            "the {what} must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn invalid_registration(message: String) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::RegistrationInvalid, message)
}

fn invalid_value(message: impl Into<String>) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::ValueInvalid, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_event_option_vocabularies_are_closed() {
        assert_eq!(LuaEventMode::parse("notify"), Some(LuaEventMode::Notify));
        assert_eq!(
            LuaEventMode::parse("transform"),
            Some(LuaEventMode::Transform)
        );
        assert_eq!(
            LuaEventMode::parse("intercept"),
            Some(LuaEventMode::Intercept)
        );
        assert_eq!(LuaEventMode::parse("observe"), None);
        assert_eq!(
            LuaEventScope::parse("instance"),
            Some(LuaEventScope::Instance)
        );
        assert_eq!(LuaEventScope::parse("local"), Some(LuaEventScope::Local));
        assert_eq!(LuaEventScope::parse("run"), None);
        assert_eq!(LuaEventScope::parse("host"), None);
    }
}
