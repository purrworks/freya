//! The immutable `freya.prompt` Lua SDK.
//!
//! The module exposes one staged operation, `freya.prompt.register`, accepted
//! only while the package entry chunk loads, and one live operation,
//! `freya.prompt.collect(context?)`, which collects active committed sections
//! through [`HostDispatcher::collect_prompt_sections`](crate::HostDispatcher::collect_prompt_sections)
//! with the Rust-owned caller identity. The descriptor table is closed:
//! only a stable `id` and an optional deterministic `priority` are accepted.
//! Unknown fields, malformed identifiers, duplicate ids in one activation and
//! priorities outside the bounded range fail closed with `REGISTRATION_INVALID`;
//! a call after the entry finished fails with `REGISTRATION_CLOSED`.
//!
//! A prompt section is a plugin contribution staged with the activation batch.
//! The Lua host never assembles prompts or interprets section text; the
//! runtime collects active contributions later, invoking each callback on its
//! owning realm owner thread.

use std::sync::Arc;

use mlua::{Function, Lua, Table, Value};

use crate::error::LuaHostError;
use crate::realm::SdkState;
use crate::registration::{LuaPromptSectionRegistration, MAX_REGISTRATION_PRIORITY};
use crate::sdk::{
    current_context, internal, register_callback, registration_invalid, required_function,
    validate_name, with_batch,
};
use crate::value::{from_lua, to_lua, validate_host_value, HostValue};

/// Installs the immutable `freya.prompt` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let prompt = lua.create_table().map_err(internal)?;
    let prompt_state = Arc::clone(state);
    prompt
        .set(
            "register",
            lua.create_function(move |lua, (definition, callback): (Value, Value)| {
                let definition = required_table(definition, "prompt section definition")?;
                let callback = required_function(callback, "prompt section callback")?;
                register_prompt_section(lua, &prompt_state, definition, callback)
            })
            .map_err(internal)?,
        )
        .map_err(internal)?;
    let collect_state = Arc::clone(state);
    prompt
        .set(
            "collect",
            lua.create_function(move |lua, context: Value| collect(lua, &collect_state, context))
                .map_err(internal)?,
        )
        .map_err(internal)?;
    crate::async_sdk::immutable_table(lua, prompt, "freya.prompt")
}

fn collect(lua: &Lua, state: &Arc<SdkState>, context_value: Value) -> mlua::Result<Value> {
    let context = current_context(state)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            crate::error::LuaHostErrorCode::Cancelled,
            "the prompt collection was cancelled before dispatch",
        )));
    }
    let context_value = if matches!(context_value, Value::Nil) {
        HostValue::Null
    } else {
        from_lua(context_value, &state.value_limits).map_err(mlua::Error::external)?
    };
    let result = state
        .dispatcher
        .collect_prompt_sections(context_value, &context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            crate::error::LuaHostErrorCode::Cancelled,
            "the prompt collection finished after cancellation",
        )));
    }
    validate_host_value(&result, &state.value_limits).map_err(mlua::Error::external)?;
    to_lua(lua, &result).map_err(mlua::Error::external)
}

fn register_prompt_section(
    lua: &Lua,
    state: &Arc<SdkState>,
    definition: Table,
    callback: Function,
) -> mlua::Result<()> {
    let mut id: Option<String> = None;
    let mut priority: Option<i64> = None;
    for pair in definition.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|error| {
            registration_invalid(format!(
                "reading the prompt section definition failed: {error}"
            ))
        })?;
        let key = match key {
            Value::String(key) => key.to_str().map_err(|error| {
                registration_invalid(format!(
                    "a prompt section field name is not valid UTF-8: {error}"
                ))
            })?,
            other => {
                return Err(registration_invalid(format!(
                    "prompt section field names must be strings, got a Lua {}",
                    other.type_name()
                )))
            }
        };
        match key.as_ref() {
            "id" => {
                id =
                    Some(match value {
                        Value::String(value) => value
                            .to_str()
                            .map(|text| text.to_string())
                            .map_err(|error| {
                                registration_invalid(format!(
                                    "the prompt section id is not valid UTF-8: {error}"
                                ))
                            })?,
                        other => {
                            return Err(registration_invalid(format!(
                                "the prompt section id must be a string, got a Lua {}",
                                other.type_name()
                            )))
                        }
                    });
            }
            "priority" => priority = Some(parse_priority(value)?),
            other => {
                return Err(registration_invalid(format!(
                    "unknown prompt section field `{other}`; allowed fields are id and priority"
                )))
            }
        }
    }
    let id = id.ok_or_else(|| registration_invalid("a prompt section requires an id"))?;
    validate_name(&id, "prompt section id")?;
    let priority = priority.unwrap_or(0);
    validate_priority(priority)?;
    with_batch(state, |batch| {
        if batch.prompt_sections.iter().any(|section| section.id == id) {
            return Err(registration_invalid(format!(
                "the prompt section id `{id}` is already registered in this load"
            )));
        }
        let callback = register_callback(lua, state, callback)?;
        batch.prompt_sections.push(LuaPromptSectionRegistration {
            id,
            priority,
            callback,
        });
        Ok(())
    })
}

/// Reads one optional deterministic priority integer from a Lua value.
///
/// Floats, non-finite numbers, booleans and strings are rejected so an order
/// key is never coerced silently.
pub(crate) fn parse_priority(value: Value) -> mlua::Result<i64> {
    match value {
        Value::Integer(priority) => Ok(priority),
        other => Err(registration_invalid(format!(
            "the registration priority must be an integer, got a Lua {}",
            other.type_name()
        ))),
    }
}

/// Rejects a priority outside the closed deterministic range.
pub(crate) fn validate_priority(priority: i64) -> mlua::Result<()> {
    if (-MAX_REGISTRATION_PRIORITY..=MAX_REGISTRATION_PRIORITY).contains(&priority) {
        Ok(())
    } else {
        Err(registration_invalid(format!(
            "the registration priority must be between -{MAX_REGISTRATION_PRIORITY} and {MAX_REGISTRATION_PRIORITY}"
        )))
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

    #[test]
    fn priorities_are_bounded_integers() {
        assert!(validate_priority(0).is_ok());
        assert!(validate_priority(MAX_REGISTRATION_PRIORITY).is_ok());
        assert!(validate_priority(-MAX_REGISTRATION_PRIORITY).is_ok());
        assert!(validate_priority(MAX_REGISTRATION_PRIORITY + 1).is_err());
    }
}
