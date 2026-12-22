//! The immutable `freya.network` Lua SDK.
//!
//! The module exposes one closed operation, `freya.network.request(options)`,
//! over the host [`HostDispatcher`](crate::HostDispatcher) network seam. The
//! options table accepts only:
//!
//! - `host`: the required exact lowercase hostname, at most
//!   [`MAX_NETWORK_HOST_BYTES`] UTF-8 bytes, with no scheme, port, path,
//!   wildcard or uppercase label;
//! - `payload`: the required raw Lua string request bytes, including embedded
//!   NUL bytes, bounded by the smaller of the realm
//!   [`ValueLimits`](crate::ValueLimits) string bound and
//!   [`MAX_NETWORK_PAYLOAD_BYTES`];
//! - `timeout_ms`: an optional positive integer millisecond deadline at most
//!   [`MAX_NETWORK_TIMEOUT_MS`], converted to a [`Duration`].
//!
//! Unknown fields, repeated fields, extra arguments and wrong value types are
//! rejected before dispatch, so Lua cannot supply an application, instance,
//! plugin, capability grant, access token, scheme, port, path, transport
//! setting or endpoint. The matching `CapabilityRequest::Network(host)` grant,
//! access issuance, transport and exact-host enforcement stay in the host
//! backend. The call returns the raw response payload bytes as a Lua string
//! and observes caller cancellation before dispatch and after the host call.
//! The module table and its function are read-only.

use std::sync::Arc;
use std::time::Duration;

use mlua::{Lua, MultiValue, Table, Value};

use crate::bridge::{
    HostNetworkRequest, MAX_NETWORK_HOST_BYTES, MAX_NETWORK_PAYLOAD_BYTES,
    MAX_NETWORK_RESPONSE_BYTES, MAX_NETWORK_TIMEOUT_MS,
};
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;

/// Installs the immutable `freya.network` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let backing = lua.create_table().map_err(sdk_internal)?;
    let request_state = Arc::clone(state);
    backing
        .set(
            "request",
            lua.create_function(move |lua, args: MultiValue| {
                request(lua, &request_state, args).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    crate::async_sdk::immutable_table(lua, backing, "freya.network")
}

fn request(lua: &Lua, state: &Arc<SdkState>, args: MultiValue) -> Result<Value, LuaHostError> {
    let label = "freya.network.request";
    let context = network_context(state, label)?;
    let request = parse_request(state, args, label)?;
    if context.is_cancelled() {
        return Err(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            format!("{label} was cancelled before dispatch"),
        ));
    }
    let response = state.dispatcher.network_request(request, &context)?;
    ensure_not_cancelled(&context, label)?;
    if response.len() > MAX_NETWORK_RESPONSE_BYTES {
        return Err(LuaHostError::new(
            LuaHostErrorCode::NetworkRejected,
            format!("the network response exceeds the {MAX_NETWORK_RESPONSE_BYTES} byte limit"),
        ));
    }
    lua.create_string(&response)
        .map(Value::String)
        .map_err(|_| {
            LuaHostError::new(
                LuaHostErrorCode::Internal,
                "the network response could not be created in Lua",
            )
        })
}

/// Parses the closed `freya.network.request` options table.
fn parse_request(
    state: &Arc<SdkState>,
    args: MultiValue,
    label: &str,
) -> Result<HostNetworkRequest, LuaHostError> {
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
    let mut host: Option<String> = None;
    let mut payload: Option<Vec<u8>> = None;
    let mut timeout: Option<Duration> = None;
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
            "host" => {
                let parsed = parse_host(value, label)?;
                if host.replace(parsed).is_some() {
                    return Err(invalid(format!("the {label} host option was repeated")));
                }
            }
            "payload" => {
                let parsed = parse_payload(state, value, label)?;
                if payload.replace(parsed).is_some() {
                    return Err(invalid(format!(
                        "the {label} payload option was repeated"
                    )));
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
            other => {
                return Err(invalid(format!(
                    "unknown {label} option `{other}`; allowed options are host, payload and timeout_ms"
                )))
            }
        }
    }
    let host = host.ok_or_else(|| invalid(format!("{label} requires a host string")))?;
    let payload = payload.ok_or_else(|| invalid(format!("{label} requires a payload string")))?;
    Ok(HostNetworkRequest {
        host,
        payload,
        timeout,
    })
}

fn parse_host(value: Value, label: &str) -> Result<String, LuaHostError> {
    let host = match value {
        Value::String(text) => text
            .to_str()
            .map_err(|_| invalid(format!("{label} host must be valid UTF-8")))?
            .to_string(),
        other => {
            return Err(invalid(format!(
                "{label} host must be a string, got a Lua {}",
                other.type_name()
            )))
        }
    };
    if host.is_empty() {
        return Err(invalid(format!("{label} host must not be empty")));
    }
    if host.len() > MAX_NETWORK_HOST_BYTES {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueLimitExceeded,
            format!("a network host must be at most {MAX_NETWORK_HOST_BYTES} UTF-8 bytes"),
        ));
    }
    if !valid_host(&host) {
        return Err(invalid(format!(
            "{label} host must be a lowercase exact hostname without a scheme, port, path or wildcard"
        )));
    }
    Ok(host)
}

fn parse_payload(
    state: &Arc<SdkState>,
    value: Value,
    label: &str,
) -> Result<Vec<u8>, LuaHostError> {
    match value {
        Value::String(text) => {
            let bytes = text.as_bytes();
            let limit = state
                .value_limits
                .max_string_bytes
                .min(MAX_NETWORK_PAYLOAD_BYTES);
            if bytes.len() > limit {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("a network payload must be at most {limit} bytes"),
                ));
            }
            Ok(bytes.to_vec())
        }
        other => Err(invalid(format!(
            "{label} payload must be a string, got a Lua {}",
            other.type_name()
        ))),
    }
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
                        "a network timeout must be at most {MAX_NETWORK_TIMEOUT_MS} milliseconds"
                    ),
                )
            })?;
            if milliseconds > MAX_NETWORK_TIMEOUT_MS {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!(
                        "a network timeout must be at most {MAX_NETWORK_TIMEOUT_MS} milliseconds"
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

fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > MAX_NETWORK_HOST_BYTES {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    })
}

fn network_context(state: &Arc<SdkState>, label: &str) -> Result<crate::CallContext, LuaHostError> {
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

fn sdk_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the freya.network SDK failed: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_network_protocol_bounds_are_explicit() {
        assert_eq!(MAX_NETWORK_HOST_BYTES, 253);
        assert_eq!(MAX_NETWORK_PAYLOAD_BYTES, 1_048_576);
        assert_eq!(MAX_NETWORK_RESPONSE_BYTES, 4_194_304);
        assert_eq!(MAX_NETWORK_TIMEOUT_MS, 300_000);
        assert!(valid_host("api.example.com"));
        assert!(!valid_host("API.example.com"));
        assert!(!valid_host("api.example.com:443"));
    }
}
