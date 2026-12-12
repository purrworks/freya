//! The minimal Freya Lua SDK.
//!
//! The SDK is installed as one immutable `freya` table. Registrations are
//! accepted only while the package entry chunk is loading; a callback is
//! stored in the realm registry and only its Rust-side identity is recorded in
//! the activation batch.

use std::sync::Arc;

use mlua::{Function, Lua, Table, Value};

use crate::bridge::HostLlmRequest;
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::{CallbackId, SdkState};
use crate::value::{from_lua, to_lua};

pub(crate) fn install(lua: &Lua, state: Arc<SdkState>) -> Result<(), LuaHostError> {
    let freya = lua.create_table().map_err(internal)?;

    let context = lua.create_table().map_err(internal)?;
    let register_state = Arc::clone(&state);
    context
        .set(
            "register_service",
            lua.create_function(move |lua, (name, callback): (String, Function)| {
                register_service(lua, &register_state, name, callback)
            })
            .map_err(internal)?,
        )
        .map_err(internal)?;
    freya.set("context", context).map_err(internal)?;

    let events = lua.create_table().map_err(internal)?;
    let event_state = Arc::clone(&state);
    events
        .set(
            "on",
            lua.create_function(move |lua, (name, callback): (String, Function)| {
                register_event(lua, &event_state, name, callback)
            })
            .map_err(internal)?,
        )
        .map_err(internal)?;
    freya.set("events", events).map_err(internal)?;

    let tools = lua.create_table().map_err(internal)?;
    let tool_state = Arc::clone(&state);
    tools
        .set(
            "register",
            lua.create_function(move |lua, (definition, callback): (Table, Function)| {
                register_tool(lua, &tool_state, definition, callback)
            })
            .map_err(internal)?,
        )
        .map_err(internal)?;
    let invoke_state = Arc::clone(&state);
    tools
        .set(
            "invoke",
            lua.create_function(move |lua, (name, arguments): (String, Value)| {
                invoke_tool(lua, &invoke_state, name, arguments)
            })
            .map_err(internal)?,
        )
        .map_err(internal)?;
    freya.set("tools", tools).map_err(internal)?;

    let llm = lua.create_table().map_err(internal)?;
    let llm_state = Arc::clone(&state);
    llm.set(
        "generate",
        lua.create_function(move |lua, request: Table| generate(lua, &llm_state, request))
            .map_err(internal)?,
    )
    .map_err(internal)?;
    freya.set("llm", llm).map_err(internal)?;

    let app = lua.create_table().map_err(internal)?;
    let command_state = Arc::clone(&state);
    app.set(
        "command",
        lua.create_function(move |lua, (name, callback): (String, Function)| {
            register_command(lua, &command_state, name, callback)
        })
        .map_err(internal)?,
    )
    .map_err(internal)?;
    freya.set("app", app).map_err(internal)?;

    let globals = lua.globals();
    globals.set("freya", freya).map_err(internal)?;
    // App Managed code receives no ambient file, process, native-module or
    // bytecode loader. The whitelist above already omits io, os, debug and
    // package; these base-library doors are removed explicitly.
    for name in [
        "dofile",
        "loadfile",
        "load",
        "require",
        "collectgarbage",
        "print",
    ] {
        globals.set(name, Value::Nil).map_err(internal)?;
    }
    Ok(())
}

fn register_service(
    lua: &Lua,
    state: &Arc<SdkState>,
    name: String,
    callback: Function,
) -> mlua::Result<()> {
    validate_name(&name, "service")?;
    let callback = register_callback(lua, state, callback)?;
    with_batch(state, |batch| batch.services.push((name, callback)))
}

fn register_event(
    lua: &Lua,
    state: &Arc<SdkState>,
    name: String,
    callback: Function,
) -> mlua::Result<()> {
    validate_name(&name, "event")?;
    let callback = register_callback(lua, state, callback)?;
    with_batch(state, |batch| batch.events.push((name, callback)))
}

fn register_command(
    lua: &Lua,
    state: &Arc<SdkState>,
    name: String,
    callback: Function,
) -> mlua::Result<()> {
    validate_name(&name, "command")?;
    let callback = register_callback(lua, state, callback)?;
    with_batch(state, |batch| batch.commands.push((name, callback)))
}

fn register_tool(
    lua: &Lua,
    state: &Arc<SdkState>,
    definition: Table,
    callback: Function,
) -> mlua::Result<()> {
    let name: String = definition.get("name")?;
    validate_name(&name, "tool")?;
    let description: Option<String> = definition.get("description")?;
    let input_schema = match definition.get::<Option<Table>>("input_schema")? {
        Some(schema) => {
            let value = from_lua(Value::Table(schema), &state.value_limits)
                .map_err(mlua::Error::external)?;
            let json = value.to_json();
            if !json.is_object() {
                return Err(mlua::Error::external(LuaHostError::new(
                    LuaHostErrorCode::RegistrationInvalid,
                    "a tool input schema must be a Lua table that converts to a JSON object",
                )));
            }
            json
        }
        None => serde_json::Value::Object(serde_json::Map::new()),
    };
    let callback = register_callback(lua, state, callback)?;
    with_batch(state, |batch| {
        batch.tools.push(crate::realm::LuaToolRegistration {
            name,
            description: description.unwrap_or_default(),
            input_schema,
            callback,
        })
    })
}

fn register_callback(
    lua: &Lua,
    state: &Arc<SdkState>,
    callback: Function,
) -> mlua::Result<CallbackId> {
    let id = state.next_callback();
    let key = lua
        .create_registry_value(callback)
        .map_err(|error| mlua::Error::external(internal(error)))?;
    let _previous = lock(&state.callbacks).insert(id, key);
    Ok(id)
}

fn with_batch(
    state: &Arc<SdkState>,
    update: impl FnOnce(&mut crate::realm::RegistrationBatch),
) -> mlua::Result<()> {
    let mut collecting = lock(&state.collecting);
    let batch = collecting.as_mut().ok_or_else(|| {
        mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::RegistrationClosed,
            "Lua registrations are only accepted while the package entry is loading",
        ))
    })?;
    update(batch);
    Ok(())
}

fn generate(lua: &Lua, state: &Arc<SdkState>, request: Table) -> mlua::Result<Table> {
    let context = current_context(state)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the model call was cancelled before it started",
        )));
    }
    let prompt: String = request.get("prompt")?;
    let mut host_request = HostLlmRequest::new(prompt);
    host_request.system = request.get::<Option<String>>("system")?;
    host_request.model = request.get::<Option<String>>("model")?;
    host_request.max_output_tokens = request.get::<Option<u32>>("max_output_tokens")?;

    let response = state
        .dispatcher
        .generate(host_request, &context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the model call was cancelled before its result was published",
        )));
    }

    let table = lua.create_table()?;
    table.set("text", response.text)?;
    table.set("model", response.model)?;
    table.set("finish", response.finish)?;
    let calls = lua.create_table()?;
    for (index, call) in response.tool_calls.iter().enumerate() {
        let call_table = lua.create_table()?;
        call_table.set("id", call.id.as_str())?;
        call_table.set("name", call.name.as_str())?;
        call_table.set(
            "arguments",
            to_lua(lua, &call.arguments).map_err(mlua::Error::external)?,
        )?;
        calls.set(index + 1, call_table)?;
    }
    table.set("tool_calls", calls)?;
    Ok(table)
}

fn invoke_tool(
    lua: &Lua,
    state: &Arc<SdkState>,
    name: String,
    arguments: Value,
) -> mlua::Result<Value> {
    let context = current_context(state)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the tool call was cancelled before it started",
        )));
    }
    let arguments = from_lua(arguments, &state.value_limits).map_err(mlua::Error::external)?;
    let result = state
        .dispatcher
        .invoke_tool(&name, &arguments, &context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the tool call was cancelled before its result was returned",
        )));
    }
    to_lua(lua, &result).map_err(mlua::Error::external)
}

fn current_context(state: &Arc<SdkState>) -> mlua::Result<crate::bridge::CallContext> {
    state.current_context().ok_or_else(|| {
        mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "no host call context is attached to this Lua invocation",
        ))
    })
}

fn validate_name(name: &str, kind: &str) -> mlua::Result<()> {
    if name.is_empty() || name.len() > 128 {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::RegistrationInvalid,
            format!("a {kind} name must contain between one and 128 bytes"),
        )));
    }
    Ok(())
}

fn internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the Lua SDK failed: {error}"),
    )
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostValue;

    #[test]
    fn names_are_bounded() {
        assert!(validate_name("svc", "service").is_ok());
        assert!(validate_name("", "service").is_err());
    }

    #[test]
    fn a_host_value_becomes_a_lua_table() {
        let lua = Lua::new();
        let value = HostValue::map([("text".to_owned(), HostValue::String("hello".to_owned()))]);
        let converted = to_lua(&lua, &value);
        assert!(converted.is_ok());
    }
}
