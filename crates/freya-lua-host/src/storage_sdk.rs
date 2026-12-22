//! The immutable `freya.storage` Lua SDK.
//!
//! The module exposes app-private persistent and ephemeral storage over the
//! host [`HostDispatcher`](crate::HostDispatcher) storage operations. The
//! surface is exactly two immutable scope tables:
//!
//! - `freya.storage.app` selects the app-persistent namespace shared by
//!   instances of one app package;
//! - `freya.storage.instance` selects the ephemeral namespace isolated to one
//!   app instance and cleared when that instance stops.
//!
//! Each scope table has the same closed operations:
//!
//! - `get(key)` returns the stored raw bytes as a Lua string, or `nil` when the
//!   key is absent;
//! - `set(key, value)` stores a Lua string as raw bytes and returns `true`;
//! - `delete(key)` removes a key and returns whether a stored value was
//!   removed;
//! - `exists(key)` returns whether one exact key is stored;
//! - `list(options?)` accepts an optional closed options table with only
//!   `prefix` (non-empty UTF-8 string) and `limit` (integer from 1 to
//!   [`MAX_STORAGE_LIST_ENTRIES`]) and returns an array of `{ key, bytes }`
//!   entry tables sorted by key; stored value bytes are never returned.
//!
//! Keys and prefixes must be valid UTF-8 strings bounded by
//! [`MAX_STORAGE_KEY_BYTES`] / [`MAX_STORAGE_PREFIX_BYTES`]; values are
//! arbitrary Lua string bytes (including embedded NUL bytes) bounded by the
//! smaller of the realm [`ValueLimits`](crate::ValueLimits) string bound and
//! [`MAX_STORAGE_VALUE_BYTES`]. The key grammar, path confinement, atomic
//! writes, quotas and persisted-record validation remain host-side in the
//! storage backend. Every operation requires the Rust-owned
//! [`CallContext`](crate::CallContext); Lua never supplies, sees or can widen
//! an application, instance, plugin, generation, permission scope, namespace,
//! filesystem path, storage root or access token.
//!
//! Every operation observes caller cancellation before dispatch and after the
//! host call returns, reports structured [`LuaHostError`] codes and leaves
//! assignment to `freya.storage`, its scope tables and their functions
//! rejected as read-only.

use std::sync::Arc;

use mlua::{Lua, MultiValue, Table, Value};

use crate::bridge::{
    HostStorageScope, MAX_STORAGE_KEY_BYTES, MAX_STORAGE_LIST_ENTRIES, MAX_STORAGE_PREFIX_BYTES,
    MAX_STORAGE_VALUE_BYTES,
};
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;

/// Installs the immutable `freya.storage` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let app = scope_module(lua, state, HostStorageScope::App, "freya.storage.app")?;
    let instance = scope_module(
        lua,
        state,
        HostStorageScope::Instance,
        "freya.storage.instance",
    )?;
    let backing = lua.create_table().map_err(sdk_internal)?;
    backing.set("app", app).map_err(sdk_internal)?;
    backing.set("instance", instance).map_err(sdk_internal)?;
    crate::async_sdk::immutable_table(lua, backing, "freya.storage")
}

fn scope_module(
    lua: &Lua,
    state: &Arc<SdkState>,
    scope: HostStorageScope,
    name: &'static str,
) -> Result<Table, LuaHostError> {
    let backing = lua.create_table().map_err(sdk_internal)?;

    let get_state = Arc::clone(state);
    backing
        .set(
            "get",
            lua.create_function(move |lua, args: MultiValue| {
                get(lua, &get_state, scope, args).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let set_state = Arc::clone(state);
    backing
        .set(
            "set",
            lua.create_function(move |_lua, args: MultiValue| {
                set(&set_state, scope, args).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let delete_state = Arc::clone(state);
    backing
        .set(
            "delete",
            lua.create_function(move |_lua, args: MultiValue| {
                delete(&delete_state, scope, args).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let exists_state = Arc::clone(state);
    backing
        .set(
            "exists",
            lua.create_function(move |_lua, args: MultiValue| {
                exists(&exists_state, scope, args).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    let list_state = Arc::clone(state);
    backing
        .set(
            "list",
            lua.create_function(move |lua, args: MultiValue| {
                list(lua, &list_state, scope, args).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;

    crate::async_sdk::immutable_table(lua, backing, name)
}

fn get(
    lua: &Lua,
    state: &Arc<SdkState>,
    scope: HostStorageScope,
    args: MultiValue,
) -> Result<Value, LuaHostError> {
    let label = operation_label(scope, "get");
    let context = storage_context(state, &label)?;
    let key = parse_key(one_arg(args, &label)?, &label)?;
    let value = state.dispatcher.storage_read(scope, &key, &context)?;
    ensure_not_cancelled(&context, &label)?;
    match value {
        Some(bytes) => lua.create_string(&bytes).map(Value::String).map_err(|_| {
            LuaHostError::new(
                LuaHostErrorCode::Internal,
                "the stored storage value could not be created in Lua",
            )
        }),
        None => Ok(Value::Nil),
    }
}

fn set(
    state: &Arc<SdkState>,
    scope: HostStorageScope,
    args: MultiValue,
) -> Result<Value, LuaHostError> {
    let label = operation_label(scope, "set");
    let context = storage_context(state, &label)?;
    let (key, value) = two_args(args, &label)?;
    let key = parse_key(key, &label)?;
    let value = parse_value(value, state, &label)?;
    state
        .dispatcher
        .storage_write(scope, &key, &value, &context)?;
    ensure_not_cancelled(&context, &label)?;
    Ok(Value::Boolean(true))
}

fn delete(
    state: &Arc<SdkState>,
    scope: HostStorageScope,
    args: MultiValue,
) -> Result<Value, LuaHostError> {
    let label = operation_label(scope, "delete");
    let context = storage_context(state, &label)?;
    let key = parse_key(one_arg(args, &label)?, &label)?;
    let removed = state.dispatcher.storage_delete(scope, &key, &context)?;
    ensure_not_cancelled(&context, &label)?;
    Ok(Value::Boolean(removed))
}

fn exists(
    state: &Arc<SdkState>,
    scope: HostStorageScope,
    args: MultiValue,
) -> Result<Value, LuaHostError> {
    let label = operation_label(scope, "exists");
    let context = storage_context(state, &label)?;
    let key = parse_key(one_arg(args, &label)?, &label)?;
    let present = state.dispatcher.storage_exists(scope, &key, &context)?;
    ensure_not_cancelled(&context, &label)?;
    Ok(Value::Boolean(present))
}

fn list(
    lua: &Lua,
    state: &Arc<SdkState>,
    scope: HostStorageScope,
    args: MultiValue,
) -> Result<Value, LuaHostError> {
    let label = operation_label(scope, "list");
    let context = storage_context(state, &label)?;
    let options = parse_list_options(args, &label)?;
    let entries =
        state
            .dispatcher
            .storage_list(scope, options.prefix.as_deref(), options.limit, &context)?;
    ensure_not_cancelled(&context, &label)?;
    let table = lua.create_table().map_err(lua_internal)?;
    for (index, entry) in entries.iter().enumerate() {
        let entry_table = lua.create_table().map_err(lua_internal)?;
        entry_table
            .set("key", entry.key.as_str())
            .map_err(lua_internal)?;
        let bytes = i64::try_from(entry.bytes).map_err(|_| {
            LuaHostError::new(
                LuaHostErrorCode::Internal,
                "a storage entry length exceeded the Lua integer range",
            )
        })?;
        entry_table.set("bytes", bytes).map_err(lua_internal)?;
        table.set(index + 1, entry_table).map_err(lua_internal)?;
    }
    Ok(Value::Table(table))
}

struct ListOptions {
    prefix: Option<String>,
    limit: usize,
}

/// Parses the closed optional `list` options table.
///
/// Only `prefix` and `limit` are accepted; every unknown field and any extra
/// argument is rejected so a script cannot smuggle a scope, identity, path or
/// token into a listing.
fn parse_list_options(args: MultiValue, label: &str) -> Result<ListOptions, LuaHostError> {
    let values: Vec<Value> = args.into_iter().collect();
    if values.is_empty() {
        return Ok(ListOptions {
            prefix: None,
            limit: MAX_STORAGE_LIST_ENTRIES,
        });
    }
    if values.len() != 1 {
        return Err(invalid(format!(
            "{label} expects zero or one options table, got {} arguments",
            values.len()
        )));
    }
    let table = match values.into_iter().next() {
        Some(Value::Table(table)) => table,
        Some(other) => {
            return Err(invalid(format!(
                "{label} expects an options table, got a Lua {}",
                other.type_name()
            )))
        }
        None => {
            return Err(LuaHostError::new(
                LuaHostErrorCode::Internal,
                "the storage list arguments were lost",
            ))
        }
    };
    let mut prefix: Option<String> = None;
    let mut limit: Option<usize> = None;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|error| {
            invalid(format!("reading the storage list options failed: {error}"))
        })?;
        let key = match key {
            Value::String(key) => key.to_str().map_err(|_| {
                invalid("a storage list option name must be valid UTF-8".to_owned())
            })?,
            other => {
                return Err(invalid(format!(
                    "storage list option names must be strings, got a Lua {}",
                    other.type_name()
                )))
            }
        };
        match key.as_ref() {
            "prefix" => {
                let parsed = parse_prefix(value, label)?;
                if prefix.replace(parsed).is_some() {
                    return Err(invalid("the storage list prefix option was repeated"));
                }
            }
            "limit" => {
                let parsed = parse_limit(value, label)?;
                if limit.replace(parsed).is_some() {
                    return Err(invalid("the storage list limit option was repeated"));
                }
            }
            other => {
                return Err(invalid(format!(
                    "unknown storage list option `{other}`; allowed options are prefix and limit"
                )))
            }
        }
    }
    Ok(ListOptions {
        prefix,
        limit: limit.unwrap_or(MAX_STORAGE_LIST_ENTRIES),
    })
}

fn storage_context(state: &Arc<SdkState>, label: &str) -> Result<crate::CallContext, LuaHostError> {
    let context = state.current_context().ok_or_else(|| {
        LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "no host call context is attached to this Lua invocation",
        )
    })?;
    if context.is_cancelled() {
        return Err(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            format!("{label} was cancelled before dispatch"),
        ));
    }
    Ok(context)
}

fn ensure_not_cancelled(context: &crate::CallContext, label: &str) -> Result<(), LuaHostError> {
    if context.is_cancelled() {
        return Err(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            format!("{label} finished after cancellation"),
        ));
    }
    Ok(())
}

fn operation_label(scope: HostStorageScope, operation: &str) -> String {
    format!("freya.storage.{}.{operation}", scope.as_str())
}

fn one_arg(args: MultiValue, label: &str) -> Result<Value, LuaHostError> {
    let mut values: Vec<Value> = args.into_iter().collect();
    if values.len() != 1 {
        return Err(invalid(format!(
            "{label} expects one argument, got {}",
            values.len()
        )));
    }
    Ok(values.remove(0))
}

fn two_args(args: MultiValue, label: &str) -> Result<(Value, Value), LuaHostError> {
    let mut values: Vec<Value> = args.into_iter().collect();
    if values.len() != 2 {
        return Err(invalid(format!(
            "{label} expects two arguments, got {}",
            values.len()
        )));
    }
    let first = values.remove(0);
    let second = values.remove(0);
    Ok((first, second))
}

fn parse_key(value: Value, label: &str) -> Result<String, LuaHostError> {
    match value {
        Value::String(text) => {
            let key = text
                .to_str()
                .map_err(|_| invalid(format!("{label} key must be valid UTF-8")))?
                .to_string();
            if key.is_empty() {
                return Err(invalid(format!("{label} key must not be empty")));
            }
            if key.len() > MAX_STORAGE_KEY_BYTES {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("a storage key must be at most {MAX_STORAGE_KEY_BYTES} UTF-8 bytes"),
                ));
            }
            Ok(key)
        }
        other => Err(invalid(format!(
            "{label} key must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn parse_prefix(value: Value, label: &str) -> Result<String, LuaHostError> {
    match value {
        Value::String(text) => {
            let prefix = text
                .to_str()
                .map_err(|_| invalid(format!("{label} prefix must be valid UTF-8")))?
                .to_string();
            if prefix.is_empty() {
                return Err(invalid(format!(
                    "{label} prefix must not be empty; omit it to list every key"
                )));
            }
            if prefix.len() > MAX_STORAGE_PREFIX_BYTES {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!(
                        "a storage list prefix must be at most {MAX_STORAGE_PREFIX_BYTES} UTF-8 bytes"
                    ),
                ));
            }
            Ok(prefix)
        }
        other => Err(invalid(format!(
            "{label} prefix must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn parse_value(value: Value, state: &Arc<SdkState>, label: &str) -> Result<Vec<u8>, LuaHostError> {
    match value {
        Value::String(text) => {
            let bytes = text.as_bytes();
            let limit = state
                .value_limits
                .max_string_bytes
                .min(MAX_STORAGE_VALUE_BYTES);
            if bytes.len() > limit {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("a storage value must be at most {limit} bytes"),
                ));
            }
            Ok(bytes.to_vec())
        }
        other => Err(invalid(format!(
            "{label} value must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn parse_limit(value: Value, label: &str) -> Result<usize, LuaHostError> {
    match value {
        Value::Integer(number) => {
            if number <= 0 {
                return Err(invalid(format!("{label} limit must be greater than zero")));
            }
            let limit = usize::try_from(number).map_err(|_| {
                LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("a storage list limit must be at most {MAX_STORAGE_LIST_ENTRIES}"),
                )
            })?;
            if limit > MAX_STORAGE_LIST_ENTRIES {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("a storage list limit must be at most {MAX_STORAGE_LIST_ENTRIES}"),
                ));
            }
            Ok(limit)
        }
        other => Err(invalid(format!(
            "{label} limit must be an integer, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn invalid(message: impl Into<String>) -> LuaHostError {
    let message = message.into();
    LuaHostError::new(LuaHostErrorCode::ValueInvalid, message)
}

fn lua_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("building the freya.storage Lua result failed: {error}"),
    )
}

fn sdk_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the freya.storage SDK failed: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_protocol_bounds_are_explicit() {
        assert_eq!(MAX_STORAGE_KEY_BYTES, 256);
        assert_eq!(MAX_STORAGE_PREFIX_BYTES, 256);
        assert_eq!(MAX_STORAGE_VALUE_BYTES, 1_048_576);
        assert_eq!(MAX_STORAGE_LIST_ENTRIES, 256);
    }
}
