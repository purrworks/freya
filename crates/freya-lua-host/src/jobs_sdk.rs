//! The immutable `freya.jobs` Lua SDK.
//!
//! The module exposes the generic background job seam over the host
//! [`HostDispatcher::submit_job`], [`HostDispatcher::job_status`],
//! [`HostDispatcher::cancel_job`], [`HostDispatcher::list_jobs`] and
//! [`HostDispatcher::wait_job`] operations:
//!
//! - `freya.jobs.submit(spec)` validates a closed spec table with the required
//!   bounded `label`, optional bounded `input` and required one-shot work
//!   function `run`, registers the function in the owning realm registry and
//!   returns the bounded receipt table `{ job_id, state, label }` immediately
//!   without running the work on the calling thread;
//! - `freya.jobs.status(job_id)` returns the bounded record table of a job
//!   owned by the caller;
//! - `freya.jobs.cancel(job_id)` requests cancellation and returns whether a
//!   live queued or running job was newly cancelled;
//! - `freya.jobs.list()` returns bounded summaries owned by the caller's plugin
//!   activation generation;
//! - `freya.jobs.wait(job_id)` is awaitable: it may only run inside a tracked
//!   `freya.async` task, suspends through the private await protocol without
//!   blocking the realm owner thread and returns the terminal record table for
//!   a succeeded or failed job, or raises `JOB_CANCELLED` when the job was
//!   cancelled or its lifecycle ended first.
//!
//! Every call requires the Rust-owned host [`CallContext`](crate::CallContext)
//! attached to the invocation; Lua supplies no app, instance, plugin,
//! generation, scope or caller identity. The job identity is an opaque
//! correlation string (`job:<n>`); the runtime validates it against the live
//! caller binding, so a forged, foreign, cross-instance, stale or revoked job
//! identity fails closed with `JOB_REJECTED`. The work callback value stays in
//! the owning realm and is released from the realm registry when the job
//! reaches a terminal state.

use std::sync::Arc;

use mlua::{Function, Lua, MultiValue, Table, Value};

use crate::async_sdk::{await_pieces, await_start_to_lua, raise_failure_function};
use crate::bridge::HostJobRequest;
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;
use crate::value::{from_lua, to_lua, HostValue};

const JOBS_PRELUDE: &str = r#"
return function(internal, marker, raw_yield, pack, unpack)
    return function(job_id)
        local first = pack(internal.wait_start(job_id))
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

/// Installs the immutable `freya.jobs` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let pieces = await_pieces(lua)?;

    let internal = lua.create_table().map_err(sdk_internal)?;
    let wait_state = Arc::clone(state);
    internal
        .set(
            "wait_start",
            lua.create_function(move |_lua, job_id: Value| -> mlua::Result<MultiValue> {
                let job_id = parse_job_id(job_id).map_err(mlua::Error::external)?;
                let start = wait_state
                    .tasks
                    .start_job_wait(&wait_state.dispatcher, job_id)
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
        .load(JOBS_PRELUDE)
        .set_name("@freya/jobs-sdk")
        .eval::<Function>()
        .map_err(sdk_internal)?;
    let wait = setup
        .call::<Function>((
            internal,
            pieces.marker,
            pieces.raw_yield,
            pieces.pack,
            pieces.unpack,
        ))
        .map_err(sdk_internal)?;

    let backing = lua.create_table().map_err(sdk_internal)?;
    let submit_state = Arc::clone(state);
    backing
        .set(
            "submit",
            lua.create_function(move |lua, spec: Value| submit(lua, &submit_state, spec))
                .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    let status_state = Arc::clone(state);
    backing
        .set(
            "status",
            lua.create_function(move |lua, job_id: Value| status(lua, &status_state, job_id))
                .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    let cancel_state = Arc::clone(state);
    backing
        .set(
            "cancel",
            lua.create_function(move |_lua, job_id: Value| cancel(&cancel_state, job_id))
                .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    let list_state = Arc::clone(state);
    backing
        .set(
            "list",
            lua.create_function(move |lua, ()| list(lua, &list_state))
                .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    backing.set("wait", wait).map_err(sdk_internal)?;
    crate::async_sdk::immutable_table(lua, backing, "freya.jobs")
}

/// Parses the closed `freya.jobs.submit` spec table and calls the dispatcher.
fn submit(lua: &Lua, state: &Arc<SdkState>, spec: Value) -> mlua::Result<Table> {
    let context = current_job_context(state)?;
    let parsed = parse_spec(state, spec).map_err(mlua::Error::external)?;
    let callback = crate::sdk::register_callback(lua, state, parsed.callback)?;
    let request = HostJobRequest {
        label: parsed.label,
        input: parsed.input,
        callback,
    };
    let receipt = match state.dispatcher.submit_job(request, &context) {
        Ok(receipt) => receipt,
        Err(error) => {
            let _removed = lock(&state.callbacks).remove(&callback);
            return Err(mlua::Error::external(error));
        }
    };
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the job submission completed after cancellation",
        )));
    }
    match to_lua(lua, &receipt).map_err(mlua::Error::external)? {
        Value::Table(table) => Ok(table),
        _ => Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::HostFailed,
            "the host job receipt is not a bounded map",
        ))),
    }
}

/// Reads the owned job record map for one job identity.
fn status(lua: &Lua, state: &Arc<SdkState>, job_id: Value) -> mlua::Result<Value> {
    let context = current_job_context(state)?;
    let job_id = parse_job_id(job_id).map_err(mlua::Error::external)?;
    let record = state
        .dispatcher
        .job_status(job_id, &context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the job status query completed after cancellation",
        )));
    }
    to_lua(lua, &record).map_err(mlua::Error::external)
}

/// Requests cancellation of one owned job.
fn cancel(state: &Arc<SdkState>, job_id: Value) -> mlua::Result<bool> {
    let context = current_job_context(state)?;
    let job_id = parse_job_id(job_id).map_err(mlua::Error::external)?;
    let cancelled = state
        .dispatcher
        .cancel_job(job_id, &context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the job cancellation completed after cancellation",
        )));
    }
    Ok(cancelled)
}

/// Lists bounded summaries owned by the caller's plugin generation.
fn list(lua: &Lua, state: &Arc<SdkState>) -> mlua::Result<Value> {
    let context = current_job_context(state)?;
    let summaries = state
        .dispatcher
        .list_jobs(&context)
        .map_err(mlua::Error::external)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the job listing completed after cancellation",
        )));
    }
    to_lua(lua, &summaries).map_err(mlua::Error::external)
}

struct ParsedSpec {
    label: String,
    input: HostValue,
    callback: Function,
}

/// Parses one closed submit spec table.
///
/// Only `label`, `input` and `run` are accepted. Unknown fields are rejected so
/// a script cannot smuggle an identity, job id, generation or forged callback.
fn parse_spec(state: &Arc<SdkState>, spec: Value) -> Result<ParsedSpec, LuaHostError> {
    let table = match spec {
        Value::Table(table) => table,
        other => {
            return Err(invalid(format!(
                "freya.jobs.submit expects a spec table, got a Lua {}",
                other.type_name()
            )))
        }
    };
    let mut label: Option<String> = None;
    let mut input: Option<HostValue> = None;
    let mut callback: Option<Function> = None;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) =
            pair.map_err(|error| invalid(format!("reading the job spec table failed: {error}")))?;
        let key = match key {
            Value::String(key) => key.to_str().map_err(|error| {
                invalid(format!("a job spec field name is not valid UTF-8: {error}"))
            })?,
            other => {
                return Err(invalid(format!(
                    "job spec field names must be strings, got a Lua {}",
                    other.type_name()
                )))
            }
        };
        match key.as_ref() {
            "label" => label = Some(parse_text(value, "label")?),
            "input" => input = Some(from_lua(value, &state.value_limits)?),
            "run" => {
                callback = Some(match value {
                    Value::Function(function) => function,
                    other => {
                        return Err(invalid(format!(
                            "the job spec run field must be a function, got a Lua {}",
                            other.type_name()
                        )))
                    }
                })
            }
            other => {
                return Err(invalid(format!(
                    "unknown job spec field `{other}`; allowed fields are label, input and run"
                )))
            }
        }
    }
    let label = label.ok_or_else(|| invalid("a job spec requires a label"))?;
    if label.is_empty() || label.len() > HostJobRequest::MAX_LABEL_BYTES {
        return Err(invalid(format!(
            "the job label must be 1 to {} UTF-8 bytes",
            HostJobRequest::MAX_LABEL_BYTES
        )));
    }
    let callback = callback.ok_or_else(|| invalid("a job spec requires a run function"))?;
    Ok(ParsedSpec {
        label,
        input: input.unwrap_or(HostValue::Null),
        callback,
    })
}

fn parse_text(value: Value, field: &str) -> Result<String, LuaHostError> {
    match value {
        Value::String(text) => text
            .to_str()
            .map(|text| text.to_string())
            .map_err(|error| invalid(format!("the job spec {field} is not valid UTF-8: {error}"))),
        other => Err(invalid(format!(
            "the job spec {field} must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

/// Parses the opaque `job:<n>` correlation string into its non-zero number.
fn parse_job_id(value: Value) -> Result<u64, LuaHostError> {
    let text = match value {
        Value::String(text) => text
            .to_str()
            .map_err(|error| invalid(format!("the job id is not valid UTF-8: {error}")))?,
        other => {
            return Err(invalid(format!(
                "a job id must be a `job:<n>` string, got a Lua {}",
                other.type_name()
            )))
        }
    };
    let digits = text
        .strip_prefix("job:")
        .ok_or_else(|| invalid(format!("the job id `{text}` is not a `job:<n>` identity")))?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid(format!(
            "the job id `{text}` is not a `job:<n>` identity"
        )));
    }
    let sequence: u64 = digits
        .parse()
        .map_err(|_| invalid(format!("the job id `{text}` is out of range")))?;
    if sequence == 0 {
        return Err(invalid("a job id number must be greater than zero"));
    }
    Ok(sequence)
}

fn current_job_context(state: &Arc<SdkState>) -> mlua::Result<crate::bridge::CallContext> {
    let context = crate::sdk::current_context(state)?;
    if context.is_cancelled() {
        return Err(mlua::Error::external(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the job operation was cancelled before dispatch",
        )));
    }
    Ok(context)
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn invalid(message: impl Into<String>) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::ValueInvalid, message)
}

fn sdk_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the freya.jobs SDK failed: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prelude_is_named_and_installs_the_wait_function() {
        let lua = Lua::new();
        let setup = lua
            .load(JOBS_PRELUDE)
            .set_name("@freya/jobs-sdk-test")
            .eval::<Function>();
        assert!(setup.is_ok());
    }

    #[test]
    fn job_ids_parse_only_the_closed_spelling() {
        let lua = Lua::new();
        for valid in ["job:1", "job:42"] {
            let value = match lua.create_string(valid) {
                Ok(value) => Value::String(value),
                Err(error) => panic!("the test string was not created: {error}"),
            };
            assert!(parse_job_id(value).is_ok());
        }
        for invalid_id in [
            "",
            "job:0",
            "job:",
            "job:-1",
            "job:x",
            "12",
            "job:999999999999999999999",
        ] {
            let value = match lua.create_string(invalid_id) {
                Ok(value) => Value::String(value),
                Err(error) => panic!("the test string was not created: {error}"),
            };
            assert!(
                parse_job_id(value).is_err(),
                "`{invalid_id}` must be rejected"
            );
        }
    }
}
