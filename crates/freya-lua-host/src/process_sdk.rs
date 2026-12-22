//! The immutable `freya.process` Lua SDK.
//!
//! The module exposes one closed operation, `freya.process.run(options)`, over
//! the host [`HostDispatcher`](crate::HostDispatcher) process seam. The
//! options table accepts only:
//!
//! - `program`: the required host-policy program key, a lowercase
//!   dot-separated identifier at most [`MAX_PROCESS_PROGRAM_BYTES`] UTF-8
//!   bytes, with no path separator or traversal;
//! - `args`: an optional sequential array of literal argument strings bounded
//!   by [`MAX_PROCESS_ARGUMENTS`] entries and [`MAX_PROCESS_ARGUMENT_BYTES`]
//!   total UTF-8 bytes; arguments must be valid UTF-8, non-empty, free of
//!   control characters and free of parent path traversal segments;
//! - `timeout_ms`: an optional positive integer millisecond deadline at most
//!   [`MAX_PROCESS_TIMEOUT_MS`], converted to a [`Duration`];
//! - `sandbox`: an optional closed sandbox requirement, either
//!   `"host_policy_only"` (the default host-policy boundary, which is not an OS
//!   sandbox) or `"os_isolation"` (which fails closed with
//!   `PROCESS_SANDBOX_UNAVAILABLE` unless the host backend can enforce OS
//!   isolation).
//!
//! Unknown fields, repeated fields, extra arguments and wrong value types are
//! rejected before dispatch, so Lua cannot supply an executable path, working
//! directory, environment variable, capability grant, access token or runner.
//! The host policy maps the program key to a fixed executable and owns the
//! environment and working directory. The call returns a fresh result table
//! `{ success, exit_code, stdout, stderr }` where `exit_code` is `nil` when the
//! platform reported none and the byte streams are raw Lua strings. The module
//! table and its function are read-only, and caller cancellation is observed
//! before dispatch and after the host call.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use mlua::{Lua, MultiValue, Table, Value};

use crate::bridge::{
    HostProcessOutput, HostProcessRequest, HostProcessSandbox, MAX_PROCESS_ARGUMENTS,
    MAX_PROCESS_ARGUMENT_BYTES, MAX_PROCESS_PROGRAM_BYTES, MAX_PROCESS_STDERR_BYTES,
    MAX_PROCESS_STDOUT_BYTES, MAX_PROCESS_TIMEOUT_MS,
};
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;

/// Installs the immutable `freya.process` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let backing = lua.create_table().map_err(sdk_internal)?;
    let run_state = Arc::clone(state);
    backing
        .set(
            "run",
            lua.create_function(move |lua, args: MultiValue| {
                run(lua, &run_state, args).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    crate::async_sdk::immutable_table(lua, backing, "freya.process")
}

fn run(lua: &Lua, state: &Arc<SdkState>, args: MultiValue) -> Result<Value, LuaHostError> {
    let label = "freya.process.run";
    let context = process_context(state, label)?;
    let request = parse_request(state, args, label)?;
    if context.is_cancelled() {
        return Err(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            format!("{label} was cancelled before dispatch"),
        ));
    }
    let output = state.dispatcher.process_run(request, &context)?;
    ensure_not_cancelled(&context, label)?;
    result_table(lua, output)
}

fn result_table(lua: &Lua, output: HostProcessOutput) -> Result<Value, LuaHostError> {
    if output.stdout.len() > MAX_PROCESS_STDOUT_BYTES
        || output.stderr.len() > MAX_PROCESS_STDERR_BYTES
    {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ProcessRejected,
            "the process output exceeds the configured byte bound",
        ));
    }
    let table = lua.create_table().map_err(lua_internal)?;
    table.set("success", output.success).map_err(lua_internal)?;
    if let Some(exit_code) = output.exit_code {
        table.set("exit_code", exit_code).map_err(lua_internal)?;
    }
    let stdout = lua.create_string(&output.stdout).map_err(lua_internal)?;
    table.set("stdout", stdout).map_err(lua_internal)?;
    let stderr = lua.create_string(&output.stderr).map_err(lua_internal)?;
    table.set("stderr", stderr).map_err(lua_internal)?;
    Ok(Value::Table(table))
}

/// Parses the closed `freya.process.run` options table.
fn parse_request(
    state: &Arc<SdkState>,
    args: MultiValue,
    label: &str,
) -> Result<HostProcessRequest, LuaHostError> {
    let mut values: Vec<Value> = args.into_iter().collect();
    if values.len() != 1 {
        return Err(invalid(format!(
            "{label} expects one request table, got {} arguments",
            values.len()
        )));
    }
    let table = match values.remove(0) {
        Value::Table(table) => table,
        other => {
            return Err(invalid(format!(
                "{label} expects a request table, got a Lua {}",
                other.type_name()
            )))
        }
    };
    let mut program: Option<String> = None;
    let mut arguments: Option<Vec<String>> = None;
    let mut timeout: Option<Duration> = None;
    let mut sandbox: Option<HostProcessSandbox> = None;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) =
            pair.map_err(|error| invalid(format!("reading the {label} table failed: {error}")))?;
        let key = match key {
            Value::String(key) => key
                .to_str()
                .map_err(|_| invalid(format!("a {label} option name must be valid UTF-8")))?,
            other => {
                return Err(invalid(format!(
                    "{label} option names must be strings, got a Lua {}",
                    other.type_name()
                )))
            }
        };
        match key.as_ref() {
            "program" => {
                let parsed = parse_program(value, label)?;
                if program.replace(parsed).is_some() {
                    return Err(invalid(format!("the {label} program option was repeated")));
                }
            }
            "args" => {
                let parsed = parse_args(state, value, label)?;
                if arguments.replace(parsed).is_some() {
                    return Err(invalid(format!("the {label} args option was repeated")));
                }
            }
            "timeout_ms" => {
                let parsed = parse_timeout(value, label)?;
                if timeout.replace(parsed).is_some() {
                    return Err(invalid(format!(
                        "the {label} timeout_ms option was repeated"
                    )));
                }
            }
            "sandbox" => {
                let parsed = parse_sandbox(value, label)?;
                if sandbox.replace(parsed).is_some() {
                    return Err(invalid(format!("the {label} sandbox option was repeated")));
                }
            }
            other => {
                return Err(invalid(format!(
                    "unknown {label} option `{other}`; allowed options are program, args, timeout_ms and sandbox"
                )))
            }
        }
    }
    let program = program.ok_or_else(|| invalid(format!("{label} requires a program string")))?;
    Ok(HostProcessRequest {
        program,
        args: arguments.unwrap_or_default(),
        timeout,
        sandbox: sandbox.unwrap_or(HostProcessSandbox::HostPolicyOnly),
    })
}

fn parse_program(value: Value, label: &str) -> Result<String, LuaHostError> {
    let program = match value {
        Value::String(text) => text
            .to_str()
            .map_err(|_| invalid(format!("{label} program must be valid UTF-8")))?
            .to_string(),
        other => {
            return Err(invalid(format!(
                "{label} program must be a string, got a Lua {}",
                other.type_name()
            )))
        }
    };
    if program.is_empty() {
        return Err(invalid(format!("{label} program must not be empty")));
    }
    if program.len() > MAX_PROCESS_PROGRAM_BYTES {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueLimitExceeded,
            format!(
                "a process program name must be at most {MAX_PROCESS_PROGRAM_BYTES} UTF-8 bytes"
            ),
        ));
    }
    if !valid_program_name(&program) {
        return Err(invalid(format!(
            "{label} program must be lowercase dot-separated segments of letters, digits, `_` or `-`"
        )));
    }
    Ok(program)
}

fn parse_args(
    state: &Arc<SdkState>,
    value: Value,
    label: &str,
) -> Result<Vec<String>, LuaHostError> {
    let table = match value {
        Value::Table(table) => table,
        other => {
            return Err(invalid(format!(
                "{label} args must be an array table, got a Lua {}",
                other.type_name()
            )))
        }
    };
    let mut indexed: BTreeMap<i64, String> = BTreeMap::new();
    let mut total_bytes = 0usize;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) =
            pair.map_err(|error| invalid(format!("reading the {label} args failed: {error}")))?;
        let index = match key {
            Value::Integer(index) => index,
            other => {
                return Err(invalid(format!(
                    "{label} args must be a sequential array with integer keys, got a Lua {} key",
                    other.type_name()
                )))
            }
        };
        if index < 1 {
            return Err(invalid(format!(
                "{label} args keys must be sequential indices starting at 1"
            )));
        }
        if index > MAX_PROCESS_ARGUMENTS as i64 {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                format!("a process request may carry at most {MAX_PROCESS_ARGUMENTS} arguments"),
            ));
        }
        let arg = match value {
            Value::String(text) => text
                .to_str()
                .map_err(|_| invalid(format!("{label} args entries must be valid UTF-8 strings")))?
                .to_string(),
            other => {
                return Err(invalid(format!(
                    "{label} args entries must be strings, got a Lua {}",
                    other.type_name()
                )))
            }
        };
        validate_argument(&arg, label)?;
        if arg.len() > state.value_limits.max_string_bytes {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                format!(
                    "a process argument must be at most {} bytes",
                    state.value_limits.max_string_bytes
                ),
            ));
        }
        total_bytes = total_bytes.checked_add(arg.len()).ok_or_else(|| {
            LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                format!("process arguments exceed the {MAX_PROCESS_ARGUMENT_BYTES} byte limit"),
            )
        })?;
        if total_bytes > MAX_PROCESS_ARGUMENT_BYTES {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                format!("process arguments exceed the {MAX_PROCESS_ARGUMENT_BYTES} byte limit"),
            ));
        }
        let _previous = indexed.insert(index, arg);
    }
    let mut args = Vec::with_capacity(indexed.len());
    for (position, (index, arg)) in indexed.into_iter().enumerate() {
        if index != (position as i64) + 1 {
            return Err(invalid(format!(
                "{label} args must be a sequential array starting at index 1"
            )));
        }
        args.push(arg);
    }
    if args.len() > MAX_PROCESS_ARGUMENTS {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueLimitExceeded,
            format!("a process request may carry at most {MAX_PROCESS_ARGUMENTS} arguments"),
        ));
    }
    Ok(args)
}

fn validate_argument(arg: &str, label: &str) -> Result<(), LuaHostError> {
    if arg.is_empty() {
        return Err(invalid(format!("{label} arguments must not be empty")));
    }
    if arg.chars().any(char::is_control) {
        return Err(invalid(format!(
            "{label} arguments must not contain control characters"
        )));
    }
    if arg.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(invalid(format!(
            "{label} arguments must not contain parent path traversal segments"
        )));
    }
    Ok(())
}

fn parse_timeout(value: Value, label: &str) -> Result<Duration, LuaHostError> {
    match value {
        Value::Integer(number) => {
            if number <= 0 {
                return Err(invalid(format!(
                    "{label} timeout_ms must be an integer greater than zero"
                )));
            }
            let milliseconds = u64::try_from(number).map_err(|_| {
                LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!(
                        "a process timeout must be at most {MAX_PROCESS_TIMEOUT_MS} milliseconds"
                    ),
                )
            })?;
            if milliseconds > MAX_PROCESS_TIMEOUT_MS {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!(
                        "a process timeout must be at most {MAX_PROCESS_TIMEOUT_MS} milliseconds"
                    ),
                ));
            }
            Ok(Duration::from_millis(milliseconds))
        }
        other => Err(invalid(format!(
            "{label} timeout_ms must be an integer number of milliseconds, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn parse_sandbox(value: Value, label: &str) -> Result<HostProcessSandbox, LuaHostError> {
    match value {
        Value::String(text) => {
            let sandbox = text
                .to_str()
                .map_err(|_| invalid(format!("{label} sandbox must be valid UTF-8")))?;
            match sandbox.as_ref() {
                "host_policy_only" => Ok(HostProcessSandbox::HostPolicyOnly),
                "os_isolation" => Ok(HostProcessSandbox::OsIsolation),
                other => Err(invalid(format!(
                    "unknown {label} sandbox `{other}`; allowed values are host_policy_only and os_isolation"
                ))),
            }
        }
        other => Err(invalid(format!(
            "{label} sandbox must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
}

fn valid_program_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_PROCESS_PROGRAM_BYTES {
        return false;
    }
    name.split('.').all(|segment| {
        if segment.is_empty() || segment.len() > 64 {
            return false;
        }
        let bytes = segment.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        is_program_edge(first)
            && is_program_edge(last)
            && bytes.iter().all(|&byte| is_program_body(byte))
    })
}

const fn is_program_edge(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

const fn is_program_body(byte: u8) -> bool {
    is_program_edge(byte) || byte == b'_' || byte == b'-'
}

fn process_context(state: &Arc<SdkState>, label: &str) -> Result<crate::CallContext, LuaHostError> {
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

fn invalid(message: impl Into<String>) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::ValueInvalid, message)
}

fn lua_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("building the freya.process Lua result failed: {error}"),
    )
}

fn sdk_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the freya.process SDK failed: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_process_protocol_bounds_are_explicit() {
        assert_eq!(MAX_PROCESS_PROGRAM_BYTES, 128);
        assert_eq!(MAX_PROCESS_ARGUMENTS, 64);
        assert_eq!(MAX_PROCESS_ARGUMENT_BYTES, 8_192);
        assert_eq!(MAX_PROCESS_STDOUT_BYTES, 1_048_576);
        assert_eq!(MAX_PROCESS_STDERR_BYTES, 1_048_576);
        assert_eq!(MAX_PROCESS_TIMEOUT_MS, 300_000);
        assert!(valid_program_name("tool.echo"));
        assert!(!valid_program_name("/bin/echo"));
        assert!(!valid_program_name("TOOL"));
    }
}
