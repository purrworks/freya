//! The `freya.async` Lua SDK and its private await protocol.
//!
//! Awaitable operations cannot yield from a synchronous Rust callback, so the
//! public `freya.async` functions that wait are thin Lua closures in a private
//! prelude. Each closure calls an internal Rust starter that either completes
//! immediately or registers one task wait and returns a wait id, then yields a
//! private marker and the wait id through the captured `coroutine.yield`. The
//! Rust task driver resumes the coroutine with `(true, result...)` or
//! `(false, failure)`, and the closure either returns the values or re-raises
//! the structured [`LuaHostError`].
//!
//! Handles are opaque userdata types with field getters backed by these
//! closure tables; a plain table with similar fields never passes type
//! validation. The `freya.async` table is an immutable proxy over a private
//! backing table.

use std::sync::Arc;

use mlua::{Function, Lua, MultiValue, Table, UserData, UserDataFields, Value};

use crate::cancel::Cancellation;
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;
use crate::stream::LuaStreamHandle;
use crate::task::{AsyncFailure, AwaitStart, LuaTaskHandle, TaskCell};

const ASYNC_PRELUDE: &str = r#"
return function(internal, marker, raw_yield, pack, unpack)
    local function await(start, ...)
        local first = pack(start(...))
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

    local function task_join(self)
        return await(internal.join_start, self)
    end

    local function task_cancel(self)
        return internal.task_cancel(self)
    end

    local function task_status(self)
        return internal.task_status(self)
    end

    local function sleep(ms)
        await(internal.sleep_start, ms)
    end

    local function stream_push(self, value)
        return await(internal.stream_push_start, self, value)
    end

    local function stream_next(self)
        return await(internal.stream_next_start, self)
    end

    local function stream_iter(self)
        return function()
            return stream_next(self)
        end
    end

    local function stream_close(self)
        return internal.stream_close(self)
    end

    local function stream_is_closed(self)
        return internal.stream_is_closed(self)
    end

    local function async_join(task)
        return await(internal.join_start, task)
    end

    local function async_cancel(task)
        return internal.task_cancel(task)
    end

    return {
        public = {
            spawn = internal.spawn,
            sleep = sleep,
            stream = internal.create_stream,
            join = async_join,
            cancel = async_cancel,
        },
        task_methods = {
            join = task_join,
            cancel = task_cancel,
            status = task_status,
        },
        stream_methods = {
            push = stream_push,
            next = stream_next,
            iter = stream_iter,
            close = stream_close,
            is_closed = stream_is_closed,
        },
    }
end
"#;

struct AsyncSdkMethods {
    task_methods: mlua::RegistryKey,
    stream_methods: mlua::RegistryKey,
}

/// Installs the immutable `freya.async` module table.
/// The private primitives shared by every awaitable `freya` SDK module.
///
/// Awaitable modules call [`await_pieces`] during SDK install, before the App
/// Managed coroutine table is removed, and use the captured `yield` with the
/// private [`AsyncMarker`](crate::task::AsyncMarker) to suspend a tracked task.
/// Each suspended task resumes with `(true, value...)` or `(false, failure)`.
pub(crate) struct AwaitPieces {
    pub(crate) marker: Value,
    pub(crate) raw_yield: Value,
    pub(crate) pack: Value,
    pub(crate) unpack: Value,
}

pub(crate) fn await_pieces(lua: &Lua) -> Result<AwaitPieces, LuaHostError> {
    let coroutine: Table = lua.globals().get("coroutine").map_err(sdk_internal)?;
    let raw_yield: Function = coroutine.get("yield").map_err(sdk_internal)?;
    let table_lib: Table = lua.globals().get("table").map_err(sdk_internal)?;
    let pack: Function = table_lib.get("pack").map_err(sdk_internal)?;
    let unpack: Function = table_lib.get("unpack").map_err(sdk_internal)?;
    let marker = lua
        .create_userdata(crate::task::AsyncMarker)
        .map_err(sdk_internal)?;
    Ok(AwaitPieces {
        marker: Value::UserData(marker),
        raw_yield: Value::Function(raw_yield),
        pack: Value::Function(pack),
        unpack: Value::Function(unpack),
    })
}

/// Builds the private `raise_failure` callback that re-raises a structured
/// [`LuaHostError`] delivered through the await protocol.
pub(crate) fn raise_failure_function(lua: &Lua) -> Result<Function, LuaHostError> {
    lua.create_function(|_lua, failure: Value| -> mlua::Result<()> {
        let userdata = match failure {
            Value::UserData(userdata) => userdata,
            _ => {
                return Err(mlua::Error::external(LuaHostError::new(
                    LuaHostErrorCode::Internal,
                    "the async failure payload is invalid",
                )))
            }
        };
        let borrowed = userdata.borrow::<AsyncFailure>().map_err(|_| {
            mlua::Error::external(LuaHostError::new(
                LuaHostErrorCode::Internal,
                "the async failure payload is invalid",
            ))
        })?;
        Err(mlua::Error::external(borrowed.0.clone()))
    })
    .map_err(sdk_internal)
}

pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let pieces = await_pieces(lua)?;
    let internal_table = build_internal_table(lua, state)?;
    let setup = lua
        .load(ASYNC_PRELUDE)
        .set_name("@freya/async-sdk")
        .eval::<Function>()
        .map_err(sdk_internal)?;
    let modules = setup
        .call::<Table>((
            internal_table,
            pieces.marker,
            pieces.raw_yield,
            pieces.pack,
            pieces.unpack,
        ))
        .map_err(sdk_internal)?;
    let public = modules.get::<Table>("public").map_err(sdk_internal)?;
    let task_methods = modules.get::<Table>("task_methods").map_err(sdk_internal)?;
    let stream_methods = modules
        .get::<Table>("stream_methods")
        .map_err(sdk_internal)?;
    let task_methods_key = lua
        .create_registry_value(task_methods)
        .map_err(sdk_internal)?;
    let stream_methods_key = lua
        .create_registry_value(stream_methods)
        .map_err(sdk_internal)?;
    let _previous = lua.set_app_data(AsyncSdkMethods {
        task_methods: task_methods_key,
        stream_methods: stream_methods_key,
    });
    immutable_table(lua, public, "freya.async")
}

fn build_internal_table(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let internal = lua.create_table().map_err(sdk_internal)?;

    let spawn_state = Arc::clone(state);
    internal
        .set(
            "spawn",
            lua.create_function(move |lua, args: MultiValue| -> mlua::Result<Value> {
                spawn(lua, &spawn_state, args)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let sleep_state = Arc::clone(state);
    internal
        .set(
            "sleep_start",
            lua.create_function(move |_lua, delay: Value| -> mlua::Result<MultiValue> {
                let delay_ms = parse_delay(delay).map_err(mlua::Error::external)?;
                let start = sleep_state
                    .tasks
                    .start_sleep(&sleep_state.dispatcher, delay_ms)
                    .map_err(mlua::Error::external)?;
                await_start_to_lua(start)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let join_state = Arc::clone(state);
    internal
        .set(
            "join_start",
            lua.create_function(move |lua, handle: Value| -> mlua::Result<MultiValue> {
                let cell = task_cell(&join_state, handle).map_err(mlua::Error::external)?;
                let start = join_state
                    .tasks
                    .start_join(lua, &cell)
                    .map_err(mlua::Error::external)?;
                await_start_to_lua(start)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let cancel_state = Arc::clone(state);
    internal
        .set(
            "task_cancel",
            lua.create_function(move |_lua, handle: Value| -> mlua::Result<bool> {
                let cell = task_cell(&cancel_state, handle).map_err(mlua::Error::external)?;
                Ok(cancel_state.tasks.cancel(&cell))
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let status_state = Arc::clone(state);
    internal
        .set(
            "task_status",
            lua.create_function(move |_lua, handle: Value| -> mlua::Result<&'static str> {
                let cell = task_cell(&status_state, handle).map_err(mlua::Error::external)?;
                Ok(cell.status_str())
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let stream_state = Arc::clone(state);
    internal
        .set(
            "create_stream",
            lua.create_function(move |lua, options: Value| -> mlua::Result<Value> {
                let handle = stream_state
                    .streams
                    .create(lua, &stream_state, options)
                    .map_err(mlua::Error::external)?;
                Ok(Value::UserData(handle))
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let push_state = Arc::clone(state);
    internal
        .set(
            "stream_push_start",
            lua.create_function(
                move |_lua, (handle, item): (Value, Value)| -> mlua::Result<MultiValue> {
                    let start = push_state
                        .streams
                        .push_start(&push_state, handle, item)
                        .map_err(mlua::Error::external)?;
                    await_start_to_lua(start)
                },
            )
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let next_state = Arc::clone(state);
    internal
        .set(
            "stream_next_start",
            lua.create_function(move |lua, handle: Value| -> mlua::Result<MultiValue> {
                let start = next_state
                    .streams
                    .next_start(lua, &next_state, handle)
                    .map_err(mlua::Error::external)?;
                await_start_to_lua(start)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let close_state = Arc::clone(state);
    internal
        .set(
            "stream_close",
            lua.create_function(move |_lua, handle: Value| -> mlua::Result<bool> {
                close_state
                    .streams
                    .close(&close_state, handle)
                    .map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let closed_state = Arc::clone(state);
    internal
        .set(
            "stream_is_closed",
            lua.create_function(move |_lua, handle: Value| -> mlua::Result<bool> {
                closed_state
                    .streams
                    .is_closed(&closed_state, handle)
                    .map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    internal
        .set("raise_failure", raise_failure_function(lua)?)
        .map_err(sdk_internal)?;
    Ok(internal)
}

fn spawn(lua: &Lua, state: &Arc<SdkState>, args: MultiValue) -> mlua::Result<Value> {
    let mut values = args.into_iter();
    let function = match values.next() {
        Some(Value::Function(function)) => function,
        Some(other) => {
            return Err(mlua::Error::external(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!(
                    "the task function must be a Lua function, got a Lua {}",
                    other.type_name()
                ),
            )))
        }
        None => {
            return Err(mlua::Error::external(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                "spawn requires a task function",
            )))
        }
    };
    let mut task_args = MultiValue::new();
    for value in values {
        task_args.push_back(value);
    }
    let context = state
        .current_context()
        .unwrap_or_default()
        .with_cancellation(Cancellation::new());
    let cell = state
        .tasks
        .spawn(lua, function, task_args, context)
        .map_err(mlua::Error::external)?;
    let handle = LuaTaskHandle {
        state: Arc::clone(state),
        cell,
    };
    Ok(Value::UserData(lua.create_userdata(handle)?))
}

fn parse_delay(value: Value) -> Result<u64, LuaHostError> {
    match value {
        Value::Integer(value) if value >= 0 => u64::try_from(value).map_err(|_| {
            LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                "the sleep delay is outside the host range",
            )
        }),
        Value::Number(value)
            if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= u64::MAX as f64 =>
        {
            Ok(value as u64)
        }
        other => Err(LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            format!(
                "the sleep delay must be a non-negative integer number of milliseconds, got a Lua {}",
                other.type_name()
            ),
        )),
    }
}

pub(crate) fn await_start_to_lua(start: AwaitStart) -> mlua::Result<MultiValue> {
    let mut values = MultiValue::new();
    match start {
        AwaitStart::Ready(results) => {
            values.push_back(Value::Boolean(false));
            for value in results.into_iter() {
                values.push_back(value);
            }
        }
        AwaitStart::Pending(wait_id) => {
            let wait_id = i64::try_from(wait_id).map_err(|_| {
                mlua::Error::external(LuaHostError::new(
                    LuaHostErrorCode::Internal,
                    "the async wait id exceeded the Lua integer range",
                ))
            })?;
            values.push_back(Value::Boolean(true));
            values.push_back(Value::Integer(wait_id));
        }
    }
    Ok(values)
}

fn task_cell(state: &Arc<SdkState>, value: Value) -> Result<Arc<TaskCell>, LuaHostError> {
    let userdata = match value {
        Value::UserData(userdata) => userdata,
        other => {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!(
                    "expected a freya.async task handle, got a Lua {}",
                    other.type_name()
                ),
            ))
        }
    };
    let borrowed = userdata.borrow::<LuaTaskHandle>().map_err(|_| {
        LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            "expected a freya.async task handle",
        )
    })?;
    if !Arc::ptr_eq(&borrowed.state, state) {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            "the task handle does not belong to this realm",
        ));
    }
    Ok(Arc::clone(&borrowed.cell))
}

pub(crate) fn immutable_table(
    lua: &Lua,
    backing: Table,
    name: &'static str,
) -> Result<Table, LuaHostError> {
    let proxy = lua.create_table().map_err(sdk_internal)?;
    let metatable = lua.create_table().map_err(sdk_internal)?;
    metatable.set("__index", backing).map_err(sdk_internal)?;
    let guard = lua
        .create_function(move |_lua, _args: MultiValue| -> mlua::Result<()> {
            Err(mlua::Error::external(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!("{name} is read-only"),
            )))
        })
        .map_err(sdk_internal)?;
    metatable.set("__newindex", guard).map_err(sdk_internal)?;
    metatable.set("__metatable", name).map_err(sdk_internal)?;
    proxy.set_metatable(Some(metatable)).map_err(sdk_internal)?;
    Ok(proxy)
}

impl UserData for LuaTaskHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("join", |lua, _handle| task_method(lua, "join"));
        fields.add_field_method_get("cancel", |lua, _handle| task_method(lua, "cancel"));
        fields.add_field_method_get("status", |lua, _handle| task_method(lua, "status"));
    }
}

impl UserData for LuaStreamHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("push", |lua, _handle| stream_method(lua, "push"));
        fields.add_field_method_get("next", |lua, _handle| stream_method(lua, "next"));
        fields.add_field_method_get("iter", |lua, _handle| stream_method(lua, "iter"));
        fields.add_field_method_get("close", |lua, _handle| stream_method(lua, "close"));
        fields.add_field_method_get("is_closed", |lua, _handle| stream_method(lua, "is_closed"));
    }
}

fn task_method(lua: &Lua, name: &str) -> mlua::Result<Value> {
    method_from_sdk(lua, name, true)
}

fn stream_method(lua: &Lua, name: &str) -> mlua::Result<Value> {
    method_from_sdk(lua, name, false)
}

fn method_from_sdk(lua: &Lua, name: &str, task: bool) -> mlua::Result<Value> {
    let methods = lua.app_data_ref::<AsyncSdkMethods>().ok_or_else(|| {
        mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Internal,
            "the async SDK method table is missing",
        ))
    })?;
    let key = if task {
        &methods.task_methods
    } else {
        &methods.stream_methods
    };
    let table = lua.registry_value::<Table>(key)?;
    table.get::<Value>(name)
}

fn sdk_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the freya.async SDK failed: {error}"),
    )
}
