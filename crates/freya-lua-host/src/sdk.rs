//! The minimal Freya Lua SDK.
//!
//! The SDK is installed as one immutable `freya` table. Registrations are
//! accepted only while the package entry chunk is loading; a callback is
//! stored in the realm registry and only its Rust-side identity is recorded in
//! the activation batch. `freya.ui.view` and `freya.ui.action` are staged
//! descriptors, `freya.prompt.register` and `freya.hooks.register` are staged
//! prompt-section and backend-hook descriptors, `freya.events.subscribe`
//! stages scoped subscriptions and `freya.events.emit` is an awaitable scoped
//! emission, `freya.ui.invalidate` and `freya.ui.asset` are live runtime
//! capability calls, and
//! `freya.log`, `freya.json`, `freya.run`, `freya.approval`, `freya.jobs`,
//! `freya.storage`, `freya.network` and `freya.process` are immutable bounded
//! diagnostic, JSON conversion, run identity/steer input, approval request,
//! generic background job, app-private storage, exact-host network request and
//! host-policy process execution modules.

use std::sync::Arc;

use mlua::{Function, Lua, Table, Value};

use crate::bridge::HostLlmRequest;
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::{InstructionMeter, SdkState};
use crate::registration::{
    CallbackId, LuaCallbackRegistration, LuaRegistrations, LuaToolRegistration,
    LuaUiActionRegistration, LuaViewRegistration,
};
use crate::trust::RealmTrustMode;
use crate::value::{from_lua, to_lua};

/// The semantic slots `ui/v1` allows a view to declare.
///
/// The Lua host keeps this closed set as protocol text instead of importing
/// runtime UI types; an unknown slot fails during load with
/// `REGISTRATION_INVALID` rather than reaching a frontend later.
const UI_VIEW_SLOTS: [&str; 4] = ["main", "sidebar", "panel", "status"];

pub(crate) fn install(
    lua: &Lua,
    state: Arc<SdkState>,
    meter: &Arc<InstructionMeter>,
    trust_mode: RealmTrustMode,
) -> Result<(), LuaHostError> {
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
    let context = crate::async_sdk::immutable_table(lua, context, "freya.context")?;
    freya.set("context", context).map_err(internal)?;

    let events = crate::events_sdk::install(lua, &state)?;
    freya.set("events", events).map_err(internal)?;

    let prompt = crate::prompt_sdk::install(lua, &state)?;
    freya.set("prompt", prompt).map_err(internal)?;

    let hooks = crate::hooks_sdk::install(lua, &state)?;
    freya.set("hooks", hooks).map_err(internal)?;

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
    let tools = crate::async_sdk::immutable_table(lua, tools, "freya.tools")?;
    freya.set("tools", tools).map_err(internal)?;

    let llm = lua.create_table().map_err(internal)?;
    let llm_state = Arc::clone(&state);
    llm.set(
        "generate",
        lua.create_function(move |lua, request: Table| generate(lua, &llm_state, request))
            .map_err(internal)?,
    )
    .map_err(internal)?;
    let llm = crate::async_sdk::immutable_table(lua, llm, "freya.llm")?;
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
    let app = crate::async_sdk::immutable_table(lua, app, "freya.app")?;
    freya.set("app", app).map_err(internal)?;

    let ui = lua.create_table().map_err(internal)?;
    let view_state = Arc::clone(&state);
    ui.set(
        "view",
        lua.create_function(move |lua, (id, options, callback): (Value, Value, Value)| {
            let id = required_string(id, "view id")?;
            let callback = required_function(callback, "view callback")?;
            register_view(lua, &view_state, id, options, callback)
        })
        .map_err(internal)?,
    )
    .map_err(internal)?;
    let action_state = Arc::clone(&state);
    ui.set(
        "action",
        lua.create_function(
            move |lua, (view_id, name, callback): (Value, Value, Value)| {
                let view_id = required_string(view_id, "view id")?;
                let name = required_string(name, "action name")?;
                let callback = required_function(callback, "action callback")?;
                register_action(lua, &action_state, view_id, name, callback)
            },
        )
        .map_err(internal)?,
    )
    .map_err(internal)?;
    let invalidate_state = Arc::clone(&state);
    ui.set(
        "invalidate",
        lua.create_function(move |_lua, view_id: Value| {
            let view_id = required_string(view_id, "view id")?;
            invalidate_ui(&invalidate_state, view_id)
        })
        .map_err(internal)?,
    )
    .map_err(internal)?;
    let asset_state = Arc::clone(&state);
    ui.set(
        "asset",
        lua.create_function(move |lua, name: Value| ui_asset(lua, &asset_state, name))
            .map_err(internal)?,
    )
    .map_err(internal)?;
    let ui = crate::async_sdk::immutable_table(lua, ui, "freya.ui")?;
    freya.set("ui", ui).map_err(internal)?;

    let log = crate::log_sdk::install(lua, &state)?;
    freya.set("log", log).map_err(internal)?;

    let json = crate::json_sdk::install(lua, &state)?;
    freya.set("json", json).map_err(internal)?;

    let run = crate::run_sdk::install(lua, &state)?;
    freya.set("run", run).map_err(internal)?;

    let async_module = crate::async_sdk::install(lua, &state)?;
    freya.set("async", async_module).map_err(internal)?;

    let approval_module = crate::approval_sdk::install(lua, &state)?;
    freya.set("approval", approval_module).map_err(internal)?;

    let services_module = crate::services_sdk::install(lua, &state)?;
    freya.set("services", services_module).map_err(internal)?;

    let jobs_module = crate::jobs_sdk::install(lua, &state)?;
    freya.set("jobs", jobs_module).map_err(internal)?;

    let storage_module = crate::storage_sdk::install(lua, &state)?;
    freya.set("storage", storage_module).map_err(internal)?;

    let network_module = crate::network_sdk::install(lua, &state)?;
    freya.set("network", network_module).map_err(internal)?;

    let process_module = crate::process_sdk::install(lua, &state)?;
    freya.set("process", process_module).map_err(internal)?;

    wrap_protected_calls(lua, meter)?;

    let globals = lua.globals();
    let freya = crate::async_sdk::immutable_table(lua, freya, "freya")?;
    globals.set("freya", freya).map_err(internal)?;
    if trust_mode == RealmTrustMode::AppManaged {
        // App Managed code receives no ambient file, process, native-module or
        // bytecode loader. The standard-library whitelist omitted io, os,
        // debug and package at state construction; the base-library doors and
        // the ambient coroutine table are removed explicitly here. The
        // coroutine yield primitive is private to the tracked task bridge
        // installed above. The host-provided immutable `require` below is the
        // only module loader and is confined to the package module root.
        for name in [
            "dofile",
            "loadfile",
            "load",
            "collectgarbage",
            "print",
            "coroutine",
        ] {
            globals.set(name, Value::Nil).map_err(internal)?;
        }
        crate::module::install(lua, &state, meter)?;
    }
    // A Host Trusted realm keeps its complete safe standard library doors.
    // Those doors expose ambient host authority and are not capability
    // confined; the realm's memory limit and instruction hook still apply.
    Ok(())
}

/// Wraps `pcall` and `xpcall` in a Lua closure so a script cannot swallow an
/// exhausted instruction budget in a loop. The wrapper stays a Lua frame, so
/// a yield inside a protected call still crosses the standard Lua `pcall`
/// continuation; a Rust wrapper would make `pcall` non-yieldable. After the
/// original call returns, the wrapper asks the host whether the sticky meter
/// is exhausted and re-raises the limit. Every enclosing wrapper does the
/// same, so the error reaches the realm boundary or the task driver.
fn wrap_protected_calls(lua: &Lua, meter: &Arc<InstructionMeter>) -> Result<(), LuaHostError> {
    let globals = lua.globals();
    let table_lib: Table = globals.get("table").map_err(internal)?;
    let pack: Function = table_lib.get("pack").map_err(internal)?;
    let unpack: Function = table_lib.get("unpack").map_err(internal)?;
    let wrap_factory = lua
        .load(
            r#"
            return function(original, check, pack, unpack)
                return function(...)
                    local results = pack(original(...))
                    check()
                    return unpack(results, 1, results.n)
                end
            end
            "#,
        )
        .set_name("@freya/protected-call-wrapper")
        .eval::<Function>()
        .map_err(internal)?;
    let check_meter = Arc::clone(meter);
    let check = lua
        .create_function(move |_lua, ()| -> mlua::Result<()> {
            if check_meter.exceeded() {
                Err(mlua::Error::external(
                    crate::realm::instruction_limit_error(),
                ))
            } else {
                Ok(())
            }
        })
        .map_err(internal)?;
    for name in ["pcall", "xpcall"] {
        let original: Function = globals.get(name).map_err(internal)?;
        let wrapper = wrap_factory
            .call::<Function>((
                original,
                Value::Function(check.clone()),
                Value::Function(pack.clone()),
                Value::Function(unpack.clone()),
            ))
            .map_err(internal)?;
        globals.set(name, wrapper).map_err(internal)?;
    }
    Ok(())
}

fn register_service(
    lua: &Lua,
    state: &Arc<SdkState>,
    name: String,
    callback: Function,
) -> mlua::Result<()> {
    validate_name(&name, "service name")?;
    with_batch(state, |batch| {
        let callback = register_callback(lua, state, callback)?;
        batch
            .services
            .push(LuaCallbackRegistration { name, callback });
        Ok(())
    })
}

fn register_command(
    lua: &Lua,
    state: &Arc<SdkState>,
    name: String,
    callback: Function,
) -> mlua::Result<()> {
    validate_name(&name, "command name")?;
    with_batch(state, |batch| {
        let callback = register_callback(lua, state, callback)?;
        batch
            .commands
            .push(LuaCallbackRegistration { name, callback });
        Ok(())
    })
}

fn register_tool(
    lua: &Lua,
    state: &Arc<SdkState>,
    definition: Table,
    callback: Function,
) -> mlua::Result<()> {
    let name: String = definition.get("name")?;
    validate_name(&name, "tool name")?;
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
    with_batch(state, |batch| {
        let callback = register_callback(lua, state, callback)?;
        batch.tools.push(LuaToolRegistration {
            name,
            description: description.unwrap_or_default(),
            input_schema,
            callback,
        });
        Ok(())
    })
}

fn register_view(
    lua: &Lua,
    state: &Arc<SdkState>,
    id: String,
    options: Value,
    callback: Function,
) -> mlua::Result<()> {
    validate_name(&id, "view id")?;
    let options = match options {
        Value::Table(options) => options,
        other => {
            return Err(registration_invalid(format!(
                "the view options must be a table, got a Lua {}",
                other.type_name()
            )))
        }
    };
    let slot = option_string(&options, "slot", "view")?
        .ok_or_else(|| registration_invalid("a UI view must declare a slot"))?;
    if !UI_VIEW_SLOTS.contains(&slot.as_str()) {
        return Err(registration_invalid(format!(
            "the view slot `{slot}` is not one of main, sidebar, panel or status"
        )));
    }
    let title = option_string(&options, "title", "view")?;
    if let Some(title) = &title {
        if title.len() > state.value_limits.max_string_bytes {
            return Err(registration_invalid(format!(
                "the view title must not exceed {} bytes",
                state.value_limits.max_string_bytes
            )));
        }
    }
    with_batch(state, |batch| {
        if batch.views.iter().any(|view| view.id == id) {
            return Err(registration_invalid(format!(
                "the view id `{id}` is already registered in this load"
            )));
        }
        let callback = register_callback(lua, state, callback)?;
        batch.views.push(LuaViewRegistration {
            id,
            slot,
            title,
            callback,
        });
        Ok(())
    })
}

fn register_action(
    lua: &Lua,
    state: &Arc<SdkState>,
    view_id: String,
    name: String,
    callback: Function,
) -> mlua::Result<()> {
    validate_name(&view_id, "view id")?;
    validate_name(&name, "action name")?;
    with_batch(state, |batch| {
        if batch
            .actions
            .iter()
            .any(|action| action.view_id == view_id && action.name == name)
        {
            return Err(registration_invalid(format!(
                "the action `{name}` is already registered for view `{view_id}` in this load"
            )));
        }
        let callback = register_callback(lua, state, callback)?;
        batch.actions.push(LuaUiActionRegistration {
            view_id,
            name,
            callback,
        });
        Ok(())
    })
}

fn ui_asset(lua: &Lua, state: &Arc<SdkState>, name: Value) -> mlua::Result<Value> {
    let name = match name {
        Value::String(value) => value
            .to_str()
            .map(|text| text.to_string())
            .map_err(|error| {
                mlua::Error::external(LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!("the UI asset name is not valid UTF-8: {error}"),
                ))
            })?,
        other => {
            return Err(mlua::Error::external(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!(
                    "the UI asset name must be a string, got a Lua {}",
                    other.type_name()
                ),
            )))
        }
    };
    if name.is_empty() || name.len() > 128 {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::UiAssetRejected,
            "a UI asset name must contain between one and 128 bytes",
        )));
    }
    let context = current_context(state)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the UI asset lookup was cancelled before dispatch",
        )));
    }
    let handle = state
        .dispatcher
        .resolve_ui_asset(&name, &context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the UI asset lookup finished after cancellation",
        )));
    }
    match handle {
        Some(handle) => Ok(Value::String(lua.create_string(handle)?)),
        None => Ok(Value::Nil),
    }
}

fn invalidate_ui(state: &Arc<SdkState>, view_id: String) -> mlua::Result<()> {
    let context = current_context(state)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the UI invalidation was cancelled before dispatch",
        )));
    }
    validate_name(&view_id, "view id")?;
    state
        .dispatcher
        .invalidate_ui(&view_id, &context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the UI invalidation finished after cancellation",
        )));
    }
    Ok(())
}

pub(crate) fn register_callback(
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

pub(crate) fn with_batch(
    state: &Arc<SdkState>,
    update: impl FnOnce(&mut LuaRegistrations) -> mlua::Result<()>,
) -> mlua::Result<()> {
    let mut collecting = lock(&state.collecting);
    let batch = collecting.as_mut().ok_or_else(|| {
        mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::RegistrationClosed,
            "Lua registrations are only accepted while the package entry is loading",
        ))
    })?;
    if batch.registration_count() >= crate::registration::MAX_REGISTRATIONS_PER_LOAD {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::RegistrationInvalid,
            format!(
                "a package load may stage at most {} registrations",
                crate::registration::MAX_REGISTRATIONS_PER_LOAD
            ),
        )));
    }
    update(batch)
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

pub(crate) fn current_context(state: &Arc<SdkState>) -> mlua::Result<crate::bridge::CallContext> {
    state.current_context().ok_or_else(|| {
        mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "no host call context is attached to this Lua invocation",
        ))
    })
}

pub(crate) fn validate_name(name: &str, kind: &str) -> mlua::Result<()> {
    if name.is_empty() || name.len() > 128 {
        return Err(registration_invalid(format!(
            "the {kind} must contain between one and 128 bytes"
        )));
    }
    Ok(())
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

pub(crate) fn required_function(value: Value, what: &str) -> mlua::Result<Function> {
    match value {
        Value::Function(function) => Ok(function),
        other => Err(registration_invalid(format!(
            "the {what} must be a function, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn option_string(table: &Table, key: &str, owner: &str) -> mlua::Result<Option<String>> {
    match table.get::<Value>(key)? {
        Value::Nil => Ok(None),
        Value::String(value) => value
            .to_str()
            .map(|text| text.to_string())
            .map(Some)
            .map_err(|error| {
                registration_invalid(format!("the {owner} {key} is not valid UTF-8: {error}"))
            }),
        other => Err(registration_invalid(format!(
            "the {owner} {key} must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn registration_invalid(message: impl Into<String>) -> mlua::Error {
    mlua::Error::external(LuaHostError::new(
        LuaHostErrorCode::RegistrationInvalid,
        message,
    ))
}

pub(crate) fn internal(error: mlua::Error) -> LuaHostError {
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
        assert!(validate_name("svc", "service name").is_ok());
        assert!(validate_name("", "service name").is_err());
    }

    #[test]
    fn the_view_slots_are_the_ui_v1_set() {
        assert_eq!(UI_VIEW_SLOTS, ["main", "sidebar", "panel", "status"]);
    }

    #[test]
    fn a_host_value_becomes_a_lua_table() {
        let lua = Lua::new();
        let value = HostValue::map([("text".to_owned(), HostValue::String("hello".to_owned()))]);
        let converted = to_lua(&lua, &value);
        assert!(converted.is_ok());
    }
}
