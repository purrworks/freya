//! The immutable `freya.json` Lua SDK.
//!
//! `encode` validates a Lua value through the bounded [`HostValue`] seam and
//! serializes it with `serde_json`. `decode` parses strict JSON text with an
//! iterative parser that rejects duplicate object keys and enforces
//! [`ValueLimits`] before installing the bounded [`HostValue`] into Lua.

use std::collections::BTreeMap;
use std::sync::Arc;

use mlua::{Lua, Table, Value};

use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::SdkState;
use crate::value::{from_lua, to_lua, HostValue, ValueLimits};

/// Installs the immutable `freya.json` module table.
pub(crate) fn install(lua: &Lua, state: &Arc<SdkState>) -> Result<Table, LuaHostError> {
    let backing = lua.create_table().map_err(sdk_internal)?;
    let encode_state = Arc::clone(state);
    backing
        .set(
            "encode",
            lua.create_function(move |_lua, value: Value| {
                encode(&encode_state, value).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    let decode_state = Arc::clone(state);
    backing
        .set(
            "decode",
            lua.create_function(move |lua, (text, options): (Value, Value)| {
                decode(lua, &decode_state, text, options).map_err(mlua::Error::external)
            })
            .map_err(sdk_internal)?,
        )
        .map_err(sdk_internal)?;
    crate::async_sdk::immutable_table(lua, backing, "freya.json")
}

fn encode(state: &Arc<SdkState>, value: Value) -> Result<String, LuaHostError> {
    let host_value = from_lua(value, &state.value_limits)?;
    let json = host_value.to_json();
    serde_json::to_string(&json).map_err(|error| {
        LuaHostError::new(
            LuaHostErrorCode::Internal,
            format!("serializing the JSON value failed: {error}"),
        )
    })
}

fn decode(
    lua: &Lua,
    state: &Arc<SdkState>,
    text: Value,
    options: Value,
) -> Result<Value, LuaHostError> {
    validate_decode_options(options)?;
    let text = match text {
        Value::String(value) => {
            let text = value.to_str().map_err(|error| {
                LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!("the JSON text is not valid UTF-8: {error}"),
                )
            })?;
            text.to_string()
        }
        other => {
            return Err(invalid(format!(
                "freya.json.decode expects a JSON string, got a Lua {}",
                other.type_name()
            )))
        }
    };
    let host_value = decode_json(&text, state.value_limits)?;
    to_lua(lua, &host_value)
}

fn validate_decode_options(options: Value) -> Result<(), LuaHostError> {
    match options {
        Value::Nil => Ok(()),
        Value::Table(table) => {
            if let Some(pair) = table.pairs::<Value, Value>().next() {
                let (key, _value) = pair.map_err(|error| {
                    invalid(format!("reading the JSON decode options failed: {error}"))
                })?;
                return match key {
                    Value::String(key) => {
                        let key = key.to_str().map_err(|error| {
                            invalid(format!(
                                "a JSON decode option key is not valid UTF-8: {error}"
                            ))
                        })?;
                        Err(invalid(format!("unknown JSON decode option `{key}`")))
                    }
                    other => Err(invalid(format!(
                        "JSON decode option keys must be strings, got a Lua {}",
                        other.type_name()
                    ))),
                };
            }
            Ok(())
        }
        other => Err(invalid(format!(
            "JSON decode options must be a table, got a Lua {}",
            other.type_name()
        ))),
    }
}

enum Frame {
    Array {
        items: Vec<HostValue>,
    },
    Object {
        map: BTreeMap<String, HostValue>,
        pending_key: Option<String>,
    },
}

enum AfterValue {
    ArrayNext,
    ArrayClose,
    ObjectNextKey,
    ObjectClose,
}

struct JsonParser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    position: usize,
    limits: ValueLimits,
    total_values: usize,
    total_string_bytes: usize,
}

fn decode_json(text: &str, limits: ValueLimits) -> Result<HostValue, LuaHostError> {
    limits.validate()?;
    JsonParser {
        text,
        bytes: text.as_bytes(),
        position: 0,
        limits,
        total_values: 0,
        total_string_bytes: 0,
    }
    .parse()
}

impl<'a> JsonParser<'a> {
    fn charge_value(&mut self) -> Result<(), LuaHostError> {
        self.total_values = self.total_values.saturating_add(1);
        if self.total_values > self.limits.max_total_values {
            return Err(limit_exceeded(format!(
                "JSON decoding exceeded {} total values and keys",
                self.limits.max_total_values
            )));
        }
        Ok(())
    }

    fn charge_string_bytes(&mut self, bytes: usize) -> Result<(), LuaHostError> {
        self.total_string_bytes = self.total_string_bytes.saturating_add(bytes);
        if self.total_string_bytes > self.limits.max_total_string_bytes {
            return Err(limit_exceeded(format!(
                "JSON decoding exceeded {} total string bytes",
                self.limits.max_total_string_bytes
            )));
        }
        Ok(())
    }

    fn parse(&mut self) -> Result<HostValue, LuaHostError> {
        let mut stack: Vec<Frame> = Vec::new();
        let mut completed: Option<HostValue> = None;
        loop {
            if let Some(value) = completed.take() {
                let action = match stack.last_mut() {
                    None => {
                        self.skip_whitespace();
                        if self.position != self.bytes.len() {
                            return Err(invalid("unexpected trailing content after JSON value"));
                        }
                        return Ok(value);
                    }
                    Some(Frame::Array { items }) => {
                        items.push(value);
                        self.skip_whitespace();
                        match self.peek() {
                            Some(b',') => {
                                self.position += 1;
                                self.skip_whitespace();
                                if self.peek() == Some(b']') {
                                    return Err(invalid("trailing comma in JSON array"));
                                }
                                if items.len() >= self.limits.max_items {
                                    return Err(limit_exceeded(format!(
                                        "a JSON array exceeded {} entries",
                                        self.limits.max_items
                                    )));
                                }
                                AfterValue::ArrayNext
                            }
                            Some(b']') => {
                                self.position += 1;
                                AfterValue::ArrayClose
                            }
                            Some(_) => {
                                return Err(invalid(
                                    "expected ',' or ']' after a JSON array element",
                                ))
                            }
                            None => return Err(invalid("unterminated JSON array")),
                        }
                    }
                    Some(Frame::Object { map, pending_key }) => {
                        let key = pending_key.take().ok_or_else(|| {
                            invalid("JSON object frame is missing its pending key")
                        })?;
                        let _previous = map.insert(key, value);
                        self.skip_whitespace();
                        match self.peek() {
                            Some(b',') => {
                                self.position += 1;
                                self.skip_whitespace();
                                if self.peek() == Some(b'}') {
                                    return Err(invalid("trailing comma in JSON object"));
                                }
                                AfterValue::ObjectNextKey
                            }
                            Some(b'}') => {
                                self.position += 1;
                                AfterValue::ObjectClose
                            }
                            Some(_) => {
                                return Err(invalid(
                                    "expected ',' or '}' after a JSON object value",
                                ))
                            }
                            None => return Err(invalid("unterminated JSON object")),
                        }
                    }
                };
                match action {
                    AfterValue::ArrayNext => {}
                    AfterValue::ArrayClose => {
                        if let Some(Frame::Array { items }) = stack.pop() {
                            self.charge_value()?;
                            completed = Some(HostValue::Array(items));
                        }
                    }
                    AfterValue::ObjectNextKey => {
                        let Some(Frame::Object { map, pending_key }) = stack.last_mut() else {
                            return Err(invalid("JSON object frame is missing"));
                        };
                        if map.len() >= self.limits.max_items {
                            return Err(limit_exceeded(format!(
                                "a JSON object exceeded {} entries",
                                self.limits.max_items
                            )));
                        }
                        let key = self.parse_object_key()?;
                        if map.contains_key(&key) {
                            return Err(invalid("a JSON object contains a duplicate key"));
                        }
                        self.skip_whitespace();
                        match self.peek() {
                            Some(b':') => self.position += 1,
                            Some(_) => return Err(invalid("expected ':' after a JSON object key")),
                            None => return Err(invalid("unterminated JSON object")),
                        }
                        *pending_key = Some(key);
                    }
                    AfterValue::ObjectClose => {
                        if let Some(Frame::Object { map, .. }) = stack.pop() {
                            self.charge_value()?;
                            completed = Some(HostValue::Map(map));
                        }
                    }
                }
                continue;
            }

            self.skip_whitespace();
            let byte = self
                .peek()
                .ok_or_else(|| invalid("unexpected end of JSON input"))?;
            match byte {
                b'{' => self.open_object(&mut stack, &mut completed)?,
                b'[' => self.open_array(&mut stack, &mut completed)?,
                b'"' => {
                    let text = self.parse_string()?;
                    self.charge_value()?;
                    completed = Some(HostValue::String(text));
                }
                b't' => {
                    self.consume_literal(b"true")?;
                    self.charge_value()?;
                    completed = Some(HostValue::Bool(true));
                }
                b'f' => {
                    self.consume_literal(b"false")?;
                    self.charge_value()?;
                    completed = Some(HostValue::Bool(false));
                }
                b'n' => {
                    self.consume_literal(b"null")?;
                    self.charge_value()?;
                    completed = Some(HostValue::Null);
                }
                b'-' | b'0'..=b'9' => {
                    let number = self.parse_number()?;
                    self.charge_value()?;
                    completed = Some(number);
                }
                _ => return Err(invalid("unexpected token in JSON input")),
            }
        }
    }

    fn open_object(
        &mut self,
        stack: &mut Vec<Frame>,
        completed: &mut Option<HostValue>,
    ) -> Result<(), LuaHostError> {
        if stack.len() >= self.limits.max_depth {
            return Err(limit_exceeded(format!(
                "JSON nesting exceeded {} levels",
                self.limits.max_depth
            )));
        }
        self.position += 1;
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.position += 1;
            self.charge_value()?;
            *completed = Some(HostValue::Map(BTreeMap::new()));
            return Ok(());
        }
        let key = self.parse_object_key()?;
        self.skip_whitespace();
        match self.peek() {
            Some(b':') => self.position += 1,
            Some(_) => return Err(invalid("expected ':' after a JSON object key")),
            None => return Err(invalid("unterminated JSON object")),
        }
        stack.push(Frame::Object {
            map: BTreeMap::new(),
            pending_key: Some(key),
        });
        Ok(())
    }

    fn open_array(
        &mut self,
        stack: &mut Vec<Frame>,
        completed: &mut Option<HostValue>,
    ) -> Result<(), LuaHostError> {
        if stack.len() >= self.limits.max_depth {
            return Err(limit_exceeded(format!(
                "JSON nesting exceeded {} levels",
                self.limits.max_depth
            )));
        }
        self.position += 1;
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.position += 1;
            self.charge_value()?;
            *completed = Some(HostValue::Array(Vec::new()));
            return Ok(());
        }
        stack.push(Frame::Array { items: Vec::new() });
        Ok(())
    }

    fn parse_object_key(&mut self) -> Result<String, LuaHostError> {
        let key = self.parse_string()?;
        self.charge_value()?;
        Ok(key)
    }

    fn parse_string(&mut self) -> Result<String, LuaHostError> {
        if self.peek() != Some(b'"') {
            return Err(invalid("expected a JSON string"));
        }
        let start = self.position;
        self.position += 1;
        loop {
            let byte = self
                .peek()
                .ok_or_else(|| invalid("unterminated JSON string"))?;
            match byte {
                b'"' => {
                    let end = self.position + 1;
                    self.position = end;
                    let token = &self.text[start..end];
                    let max_raw = self
                        .limits
                        .max_string_bytes
                        .saturating_mul(6)
                        .saturating_add(2);
                    if token.len() > max_raw {
                        return Err(limit_exceeded(format!(
                            "a string exceeded {} bytes",
                            self.limits.max_string_bytes
                        )));
                    }
                    let decoded = serde_json::from_str::<String>(token)
                        .map_err(|error| invalid(format!("malformed JSON string: {error}")))?;
                    if decoded.len() > self.limits.max_string_bytes {
                        return Err(limit_exceeded(format!(
                            "a string exceeded {} bytes",
                            self.limits.max_string_bytes
                        )));
                    }
                    self.charge_string_bytes(decoded.len())?;
                    return Ok(decoded);
                }
                b'\\' => {
                    self.position += 1;
                    if self.peek().is_none() {
                        return Err(invalid("unterminated JSON string escape"));
                    }
                    self.position += 1;
                }
                byte if byte < 0x20 => {
                    return Err(invalid(
                        "a JSON string contains an unescaped control character",
                    ));
                }
                _ => self.position += 1,
            }
        }
    }

    fn parse_number(&mut self) -> Result<HostValue, LuaHostError> {
        let start = self.position;
        if self.peek() == Some(b'-') {
            self.position += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.position += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(invalid("a JSON number cannot have a leading zero"));
                }
            }
            Some(b'1'..=b'9') => {
                self.position += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.position += 1;
                }
            }
            _ => return Err(invalid("expected a digit in JSON number")),
        }
        if self.peek() == Some(b'.') {
            self.position += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(invalid(
                    "expected digits after the decimal point in JSON number",
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.position += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(invalid("expected digits in JSON number exponent"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
        }
        let token = &self.text[start..self.position];
        let number: serde_json::Number = token
            .parse()
            .map_err(|_| invalid("a JSON number is invalid or outside the host value model"))?;
        if let Some(integer) = number.as_i64() {
            return Ok(HostValue::Integer(integer));
        }
        match number.as_f64() {
            Some(float) if float.is_finite() => Ok(HostValue::Float(float)),
            _ => Err(invalid("a JSON number is outside the host value model")),
        }
    }

    fn consume_literal(&mut self, literal: &[u8]) -> Result<(), LuaHostError> {
        let Some(rest) = self.bytes.get(self.position..) else {
            return Err(invalid("unexpected end of JSON input"));
        };
        if !rest.starts_with(literal) {
            return Err(invalid("invalid JSON literal"));
        }
        self.position += literal.len();
        Ok(())
    }

    fn skip_whitespace(&mut self) {
        while let Some(byte) = self.peek() {
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                self.position += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }
}

fn invalid(message: impl Into<String>) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::ValueInvalid, message)
}

fn limit_exceeded(message: impl Into<String>) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::ValueLimitExceeded, message)
}

fn sdk_internal(error: mlua::Error) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::Internal,
        format!("installing the freya.json SDK failed: {error}"),
    )
}
