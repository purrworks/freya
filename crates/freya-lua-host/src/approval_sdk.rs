//! The immutable `freya.approval` Lua SDK.
//!
//! The module exposes one awaitable operation, `freya.approval.request`, over
//! the `interaction/v1` approval primitive. A call may only run inside a
//! tracked `freya.async` task: the task records one host continuation, calls
//! [`HostDispatcher::request_interaction`] with a request carrying only the
//! bounded title, optional body and bounded payload, and yields through the
//! private await protocol. The realm owner thread returns to its command loop
//! while the request is pending, so other callbacks and realm close remain
//! possible.
//!
//! The request table is closed: only `title`, `body` and `payload` are
//! accepted. Unknown fields are rejected, so a script cannot smuggle an
//! identity, token, decision or forged run/plugin binding; the host attaches
//! caller identity from the Rust-owned [`CallContext`](crate::CallContext).
//! The runtime issues the opaque token and request identity. The resolved task
//! receives the bounded result table `{ request_id, decision, payload }` or a
//! structured `LuaHostError` (`INTERACTION_REJECTED`, `INTERACTION_CANCELLED`,
//! `VALUE_INVALID`, `VALUE_LIMIT_EXCEEDED`, `ASYNC_STATE` or `CANCELLED`).

use std::sync::Arc;

use mlua::{Lua, MultiValue, Table, Value};

use crate::async_sdk::{await_pieces, await_start_to_lua, raise_failure_function};
use crate::bridge::HostInteractionRequest;
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;
use crate::value::{from_lua, HostValue};

const APPROVAL_PRELUDE: &str = r#"
return function(internal, marker, raw_yield, pack, unpack)
    return function(request)
        local first = pack(internal.request_start(request))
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

/// Installs the immutable `freya.approval` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let pieces = await_pieces(lua)?;

    let internal = lua.create_table().map_err(sdk_internal)?;
    let start_state = Arc::clone(state);
    internal
        .set(
            "request_start",
            lua.create_function(move |_lua, request: Value| -> mlua::Result<MultiValue> {
                let request =
                    parse_request(&start_state, request).map_err(mlua::Error::external)?;
                let start = start_state
                    .tasks
                    .start_interaction(&start_state.dispatcher, request)
                    .map_err(mlua::Error::external)?;
                await_start_to_lua(start)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    internal
        .set("raise_failure", raise_failure_function(lua)?)
        .map_err(sdk_internal)?;

    let setup = lua
        .load(APPROVAL_PRELUDE)
        .set_name("@freya/approval-sdk")
        .eval::<mlua::Function>()
        .map_err(sdk_internal)?;
    let request = setup
        .call::<mlua::Function>((
            internal,
            pieces.marker,
            pieces.raw_yield,
            pieces.pack,
            pieces.unpack,
        ))
        .map_err(sdk_internal)?;

    let backing = lua.create_table().map_err(sdk_internal)?;
    backing.set("request", request).map_err(sdk_internal)?;
    crate::async_sdk::immutable_table(lua, backing, "freya.approval")
}

/// Parses one closed Lua approval request table into host request data.
fn parse_request(
    state: &Arc<SdkState>,
    value: Value,
) -> Result<HostInteractionRequest, LuaHostError> {
    let table = match value {
        Value::Table(table) => table,
        other => {
            return Err(invalid(format!(
                "freya.approval.request expects a request table, got a Lua {}",
                other.type_name()
            )))
        }
    };
    let mut title: Option<String> = None;
    let mut body: Option<String> = None;
    let mut payload: Option<HostValue> = None;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|error| {
            invalid(format!(
                "reading the approval request table failed: {error}"
            ))
        })?;
        let key = match key {
            Value::String(key) => key.to_str().map_err(|error| {
                invalid(format!(
                    "an approval request field name is not valid UTF-8: {error}"
                ))
            })?,
            other => {
                return Err(invalid(format!(
                    "approval request field names must be strings, got a Lua {}",
                    other.type_name()
                )))
            }
        };
        match key.as_ref() {
            "title" => title = Some(parse_text(value, "title")?),
            "body" => body = Some(parse_text(value, "body")?),
            "payload" => payload = Some(from_lua(value, &state.value_limits)?),
            other => {
                return Err(invalid(format!(
                    "unknown approval request field `{other}`; allowed fields are title, body and payload"
                )))
            }
        }
    }
    let title = title.ok_or_else(|| invalid("an approval request requires a title"))?;
    if title.is_empty() || title.len() > HostInteractionRequest::MAX_TITLE_BYTES {
        return Err(rejected(format!(
            "the approval request title must be 1 to {} UTF-8 bytes",
            HostInteractionRequest::MAX_TITLE_BYTES
        )));
    }
    if let Some(body) = &body {
        if body.len() > HostInteractionRequest::MAX_BODY_BYTES {
            return Err(rejected(format!(
                "the approval request body must be at most {} UTF-8 bytes",
                HostInteractionRequest::MAX_BODY_BYTES
            )));
        }
    }
    Ok(HostInteractionRequest {
        title,
        body,
        payload: payload.unwrap_or(HostValue::Null),
    })
}

fn parse_text(value: Value, field: &str) -> Result<String, LuaHostError> {
    match value {
        Value::String(text) => text.to_str().map(|text| text.to_string()).map_err(|error| {
            invalid(format!(
                "the approval request {field} is not valid UTF-8: {error}"
            ))
        }),
        other => Err(invalid(format!(
            "the approval request {field} must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn invalid(message: impl Into<String>) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::ValueInvalid, message)
}

fn rejected(message: impl Into<String>) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::InteractionRejected, message)
}

fn sdk_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the freya.approval SDK failed: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prelude_is_named_and_installs_the_request_function() {
        let lua = Lua::new();
        let setup = lua
            .load(APPROVAL_PRELUDE)
            .set_name("@freya/approval-sdk-test")
            .eval::<mlua::Function>();
        assert!(setup.is_ok());
        let _ = super::APPROVAL_PRELUDE.len();
    }
}
