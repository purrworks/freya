//! The bounded value model exchanged between Rust authority and Lua.
//!
//! Lua functions, threads, userdata and metatable magic never cross this
//! boundary. A table is either a sequential array or a string-keyed map;
//! sparse, mixed or cyclic tables are rejected instead of being silently
//! reinterpreted.

use std::collections::{BTreeMap, HashSet};
use std::ffi::c_void;

use mlua::{Lua, Table, Value};

use crate::error::{LuaHostError, LuaHostErrorCode};

/// Default whole-value node budget applied by [`ValueLimits::new`] and
/// [`ValueLimits::default`].
const DEFAULT_MAX_TOTAL_VALUES: usize = 65_536;

/// Default whole-value copied string byte budget applied by
/// [`ValueLimits::new`] and [`ValueLimits::default`].
const DEFAULT_MAX_TOTAL_STRING_BYTES: usize = 4 * 1024 * 1024;

/// Limits applied to one [`HostValue`] conversion.
///
/// Per-container depth, item and string bounds alone do not bound the whole
/// conversion: a Lua value can reference the same acyclic table or string from
/// many places, and each occurrence is copied into the owned [`HostValue`]
/// tree. `max_total_values` and `max_total_string_bytes` bound the complete
/// conversion, so a small shared DAG is rejected with
/// `VALUE_LIMIT_EXCEEDED` before it expands exponentially or copies one large
/// string many times. Shared references within the budgets convert normally as
/// independent owned copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValueLimits {
    /// Maximum nesting depth. A scalar has depth zero.
    pub max_depth: usize,
    /// Maximum number of entries in one array or map.
    pub max_items: usize,
    /// Maximum UTF-8 byte length of one string or map key.
    pub max_string_bytes: usize,
    /// Maximum total number of visited values and map keys in one conversion.
    ///
    /// Every visited value and every map key counts once, including repeated
    /// occurrences of one shared Lua table, string or key. The root value
    /// counts once.
    pub max_total_values: usize,
    /// Maximum total UTF-8 bytes of strings and map keys copied in one
    /// conversion.
    ///
    /// Every copied string and key charges its byte length, including repeated
    /// occurrences of the same shared Lua string.
    pub max_total_string_bytes: usize,
}

impl ValueLimits {
    /// Creates explicit per-container limits with the default whole-value
    /// budgets.
    ///
    /// The public `max_total_values` and `max_total_string_bytes` fields keep
    /// their default budgets; construct with struct update syntax to override
    /// them.
    pub const fn new(max_depth: usize, max_items: usize, max_string_bytes: usize) -> Self {
        Self {
            max_depth,
            max_items,
            max_string_bytes,
            max_total_values: DEFAULT_MAX_TOTAL_VALUES,
            max_total_string_bytes: DEFAULT_MAX_TOTAL_STRING_BYTES,
        }
    }

    /// Rejects a limit set that could not bound a conversion.
    pub fn validate(&self) -> Result<(), LuaHostError> {
        if self.max_depth == 0
            || self.max_items == 0
            || self.max_string_bytes == 0
            || self.max_total_values == 0
            || self.max_total_string_bytes == 0
        {
            return Err(LuaHostError::new(
                LuaHostErrorCode::InvalidConfig,
                "value limits must all be greater than zero",
            ));
        }
        Ok(())
    }
}

impl Default for ValueLimits {
    fn default() -> Self {
        Self::new(16, 4096, 1_048_576)
    }
}

/// A value that may cross a Rust/Lua boundary.
///
/// A Lua table is classified as an array only when it uses sequential integer
/// keys starting at one; a string-keyed table is a map, and an empty table is
/// an empty map because it carries no key that would disambiguate it. A map
/// entry whose value is [`HostValue::Null`] is omitted when the value is
/// installed in a Lua table, because Lua has no nil-valued table slot.
#[derive(Clone, Debug, PartialEq)]
pub enum HostValue {
    /// The absence of a value.
    Null,
    /// A boolean.
    Bool(bool),
    /// A signed 64-bit integer.
    Integer(i64),
    /// A finite double-precision number.
    Float(f64),
    /// A UTF-8 string.
    String(String),
    /// An ordered array.
    Array(Vec<HostValue>),
    /// A map with string keys, iterated in key order.
    Map(BTreeMap<String, HostValue>),
}

impl HostValue {
    /// Creates an array value.
    pub fn array(values: impl IntoIterator<Item = HostValue>) -> Self {
        Self::Array(values.into_iter().collect())
    }

    /// Creates a map value.
    pub fn map(values: impl IntoIterator<Item = (String, HostValue)>) -> Self {
        Self::Map(values.into_iter().collect())
    }

    /// Returns the string value, if this is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    /// Returns the integer value, if this is one.
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    /// Returns the boolean value, if this is one.
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Returns the array entries, if this is an array.
    pub fn as_array(&self) -> Option<&[HostValue]> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    /// Returns the map entries, if this is a map.
    pub fn as_map(&self) -> Option<&BTreeMap<String, HostValue>> {
        match self {
            Self::Map(values) => Some(values),
            _ => None,
        }
    }

    /// Returns one map entry by key.
    pub fn get(&self, key: &str) -> Option<&HostValue> {
        self.as_map().and_then(|values| values.get(key))
    }

    /// Converts a JSON value into the bounded host value model.
    ///
    /// JSON cannot express a non-finite number, a function or a table cycle,
    /// so this conversion only enforces the configured depth, item, string and
    /// whole-value total budgets.
    pub fn from_json(
        value: &serde_json::Value,
        limits: &ValueLimits,
    ) -> Result<Self, LuaHostError> {
        limits.validate()?;
        let mut budget = ConversionBudget::default();
        from_json_at(value, limits, 0, &mut budget)
    }

    /// Parses JSON text into the bounded host value model.
    pub fn from_json_str(text: &str, limits: &ValueLimits) -> Result<Self, LuaHostError> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!("the value is not valid JSON: {error}"),
            )
        })?;
        Self::from_json(&value, limits)
    }

    /// Validates this value against `limits` without recursing on the
    /// caller's stack.
    ///
    /// Depth, per-container item and string bounds, the whole-value total
    /// value and string byte budgets and value finiteness are all checked.
    ///
    /// # Errors
    ///
    /// Returns [`LuaHostErrorCode::InvalidConfig`] for a limit set with a zero
    /// budget, [`LuaHostErrorCode::ValueInvalid`] for a non-finite float and
    /// [`LuaHostErrorCode::ValueLimitExceeded`] when a bound is exceeded.
    pub fn validate(&self, limits: &ValueLimits) -> Result<(), LuaHostError> {
        validate_host_value(self, limits)
    }

    /// Converts this value into JSON.
    ///
    /// A `Float` that is not finite has no JSON representation; it becomes
    /// `null`. Values produced by a Lua conversion are already finite.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Bool(value) => serde_json::Value::Bool(*value),
            Self::Integer(value) => serde_json::Value::Number((*value).into()),
            Self::Float(value) => serde_json::Number::from_f64(*value)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Self::String(value) => serde_json::Value::String(value.clone()),
            Self::Array(values) => {
                serde_json::Value::Array(values.iter().map(HostValue::to_json).collect())
            }
            Self::Map(values) => serde_json::Value::Object(
                values
                    .iter()
                    .map(|(key, value)| (key.clone(), value.to_json()))
                    .collect(),
            ),
        }
    }
}

impl From<bool> for HostValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for HostValue {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl From<i32> for HostValue {
    fn from(value: i32) -> Self {
        Self::Integer(i64::from(value))
    }
}

impl From<u32> for HostValue {
    fn from(value: u32) -> Self {
        Self::Integer(i64::from(value))
    }
}

impl From<f64> for HostValue {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<&str> for HostValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for HostValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<Vec<HostValue>> for HostValue {
    fn from(value: Vec<HostValue>) -> Self {
        Self::Array(value)
    }
}

impl From<BTreeMap<String, HostValue>> for HostValue {
    fn from(value: BTreeMap<String, HostValue>) -> Self {
        Self::Map(value)
    }
}

/// Whole-value accounting for one conversion or validation pass.
///
/// Per-table limits do not bound repeated occurrences of a shared Lua table,
/// string or key. Every visited value and map key charges one unit and every
/// copied string or key charges its UTF-8 bytes, so a small shared DAG rejects
/// with `VALUE_LIMIT_EXCEEDED` before it expands without bound.
#[derive(Clone, Copy, Debug, Default)]
struct ConversionBudget {
    values: usize,
    string_bytes: usize,
}

impl ConversionBudget {
    fn charge_value(&mut self, limits: &ValueLimits) -> Result<(), LuaHostError> {
        self.values = self.values.saturating_add(1);
        if self.values > limits.max_total_values {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                format!(
                    "a value exceeded the total budget of {} values",
                    limits.max_total_values
                ),
            ));
        }
        Ok(())
    }

    fn charge_string(&mut self, text: &str, limits: &ValueLimits) -> Result<(), LuaHostError> {
        check_string(text, limits)?;
        self.string_bytes = self.string_bytes.saturating_add(text.len());
        if self.string_bytes > limits.max_total_string_bytes {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                format!(
                    "strings exceeded the total budget of {} bytes",
                    limits.max_total_string_bytes
                ),
            ));
        }
        Ok(())
    }

    fn charge_key(&mut self, key: &str, limits: &ValueLimits) -> Result<(), LuaHostError> {
        self.charge_value(limits)?;
        self.charge_string(key, limits)
    }
}

pub(crate) fn from_lua(value: Value, limits: &ValueLimits) -> Result<HostValue, LuaHostError> {
    limits.validate()?;
    let mut active = HashSet::new();
    let mut budget = ConversionBudget::default();
    from_lua_at(value, limits, 0, &mut active, &mut budget)
}

fn from_lua_at(
    value: Value,
    limits: &ValueLimits,
    depth: usize,
    active: &mut HashSet<*const c_void>,
    budget: &mut ConversionBudget,
) -> Result<HostValue, LuaHostError> {
    budget.charge_value(limits)?;
    match value {
        Value::Nil => Ok(HostValue::Null),
        Value::Boolean(value) => Ok(HostValue::Bool(value)),
        Value::Integer(value) => Ok(HostValue::Integer(value)),
        Value::Number(value) => {
            if !value.is_finite() {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    "a Lua number must be finite",
                ));
            }
            Ok(HostValue::Float(value))
        }
        Value::String(value) => {
            let text = value.to_str().map_err(|error| {
                LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!("a Lua string is not valid UTF-8: {error}"),
                )
            })?;
            budget.charge_string(&text, limits)?;
            Ok(HostValue::String(text.to_string()))
        }
        Value::Table(table) => from_lua_table(table, limits, depth + 1, active, budget),
        other => Err(LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            format!(
                "a Lua {} cannot cross the host value boundary",
                other.type_name()
            ),
        )),
    }
}

fn from_lua_table(
    table: Table,
    limits: &ValueLimits,
    depth: usize,
    active: &mut HashSet<*const c_void>,
    budget: &mut ConversionBudget,
) -> Result<HostValue, LuaHostError> {
    if depth > limits.max_depth {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueLimitExceeded,
            format!("table nesting exceeded {} levels", limits.max_depth),
        ));
    }

    let pointer = table.to_pointer();
    if !active.insert(pointer) {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            "a Lua table contains a reference cycle",
        ));
    }

    let result = read_lua_table(&table, limits, depth, active, budget);
    let _removed = active.remove(&pointer);
    result
}

fn read_lua_table(
    table: &Table,
    limits: &ValueLimits,
    depth: usize,
    active: &mut HashSet<*const c_void>,
    budget: &mut ConversionBudget,
) -> Result<HostValue, LuaHostError> {
    let mut entries = Vec::new();
    for pair in table.clone().pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|error| {
            lua_allocation_error(
                error,
                LuaHostErrorCode::ValueInvalid,
                "reading a Lua table failed",
            )
        })?;
        entries.push((key, value));
        if entries.len() > limits.max_items {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                format!("a table exceeded {} entries", limits.max_items),
            ));
        }
    }

    if entries.is_empty() {
        return Ok(HostValue::Map(BTreeMap::new()));
    }

    let all_integers = entries
        .iter()
        .all(|(key, _)| matches!(key, Value::Integer(_)));
    if all_integers {
        let mut indexed = entries
            .into_iter()
            .map(|(key, value)| match key {
                Value::Integer(index) => Ok((index, value)),
                _ => Err(LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    "a table key changed type while it was being read",
                )),
            })
            .collect::<Result<Vec<_>, LuaHostError>>()?;
        indexed.sort_by_key(|(index, _)| *index);
        let sequential = indexed
            .iter()
            .enumerate()
            .all(|(position, (index, _))| *index == position as i64 + 1);
        if !sequential {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                "an array table must use sequential integer keys starting at one",
            ));
        }
        let mut values = Vec::with_capacity(indexed.len());
        for (_, value) in indexed {
            values.push(from_lua_at(value, limits, depth, active, budget)?);
        }
        return Ok(HostValue::Array(values));
    }

    let all_strings = entries
        .iter()
        .all(|(key, _)| matches!(key, Value::String(_)));
    if !all_strings {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            "a map table must use string keys only",
        ));
    }

    let mut values = BTreeMap::new();
    for (key, value) in entries {
        let key = match key {
            Value::String(key) => key.to_str().map_err(|error| {
                LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!("a Lua table key is not valid UTF-8: {error}"),
                )
            })?,
            _ => {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    "a map table must use string keys only",
                ));
            }
        };
        budget.charge_key(&key, limits)?;
        let value = from_lua_at(value, limits, depth, active, budget)?;
        let _previous = values.insert(key.to_string(), value);
    }
    Ok(HostValue::Map(values))
}

fn check_string(value: &str, limits: &ValueLimits) -> Result<(), LuaHostError> {
    if value.len() > limits.max_string_bytes {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueLimitExceeded,
            format!("a string exceeded {} bytes", limits.max_string_bytes),
        ));
    }
    Ok(())
}

/// Validates a host value against `limits` without recursing on the caller's
/// stack.
pub(crate) fn validate_host_value(
    value: &HostValue,
    limits: &ValueLimits,
) -> Result<(), LuaHostError> {
    limits.validate()?;
    let mut budget = ConversionBudget::default();
    let mut stack = vec![(value, 0usize)];
    while let Some((value, depth)) = stack.pop() {
        budget.charge_value(limits)?;
        match value {
            HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => {}
            HostValue::Float(number) => {
                if !number.is_finite() {
                    return Err(LuaHostError::new(
                        LuaHostErrorCode::ValueInvalid,
                        "a host float must be finite",
                    ));
                }
            }
            HostValue::String(text) => budget.charge_string(text, limits)?,
            HostValue::Array(values) => {
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(LuaHostError::new(
                        LuaHostErrorCode::ValueLimitExceeded,
                        format!("host value nesting exceeded {} levels", limits.max_depth),
                    ));
                }
                if values.len() > limits.max_items {
                    return Err(LuaHostError::new(
                        LuaHostErrorCode::ValueLimitExceeded,
                        format!("a host value array exceeded {} entries", limits.max_items),
                    ));
                }
                for child in values {
                    stack.push((child, child_depth));
                }
            }
            HostValue::Map(values) => {
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(LuaHostError::new(
                        LuaHostErrorCode::ValueLimitExceeded,
                        format!("host value nesting exceeded {} levels", limits.max_depth),
                    ));
                }
                if values.len() > limits.max_items {
                    return Err(LuaHostError::new(
                        LuaHostErrorCode::ValueLimitExceeded,
                        format!("a host value map exceeded {} entries", limits.max_items),
                    ));
                }
                for (key, child) in values {
                    budget.charge_key(key, limits)?;
                    stack.push((child, child_depth));
                }
            }
        }
    }
    Ok(())
}

/// Maps a Lua allocation or conversion failure while preserving a Lua memory
/// exhaustion as [`LuaHostErrorCode::MemoryLimit`] instead of a generic value
/// error.
fn lua_allocation_error(
    error: mlua::Error,
    fallback_code: LuaHostErrorCode,
    context: &str,
) -> LuaHostError {
    match error {
        mlua::Error::MemoryError(detail) => LuaHostError::new(
            LuaHostErrorCode::MemoryLimit,
            format!("{context}: {detail}"),
        ),
        other => LuaHostError::new(fallback_code, format!("{context}: {other}")),
    }
}

pub(crate) fn to_lua(lua: &Lua, value: &HostValue) -> Result<Value, LuaHostError> {
    match value {
        HostValue::Null => Ok(Value::Nil),
        HostValue::Bool(value) => Ok(Value::Boolean(*value)),
        HostValue::Integer(value) => Ok(Value::Integer(*value)),
        HostValue::Float(value) => {
            if !value.is_finite() {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    "a host float must be finite",
                ));
            }
            Ok(Value::Number(*value))
        }
        HostValue::String(value) => lua
            .create_string(value)
            .map(Value::String)
            .map_err(|error| {
                lua_allocation_error(
                    error,
                    LuaHostErrorCode::ValueInvalid,
                    "a string could not be created in Lua",
                )
            }),
        HostValue::Array(values) => {
            let table = lua.create_table().map_err(|error| {
                lua_allocation_error(
                    error,
                    LuaHostErrorCode::Internal,
                    "an array table could not be created in Lua",
                )
            })?;
            for (index, value) in values.iter().enumerate() {
                let converted = to_lua(lua, value)?;
                table.set(index + 1, converted).map_err(|error| {
                    lua_allocation_error(
                        error,
                        LuaHostErrorCode::Internal,
                        "an array entry could not be written to Lua",
                    )
                })?;
            }
            Ok(Value::Table(table))
        }
        HostValue::Map(values) => {
            let table = lua.create_table().map_err(|error| {
                lua_allocation_error(
                    error,
                    LuaHostErrorCode::Internal,
                    "a map table could not be created in Lua",
                )
            })?;
            for (key, value) in values {
                let converted = to_lua(lua, value)?;
                table.set(key.as_str(), converted).map_err(|error| {
                    lua_allocation_error(
                        error,
                        LuaHostErrorCode::Internal,
                        "a map entry could not be written to Lua",
                    )
                })?;
            }
            Ok(Value::Table(table))
        }
    }
}

fn from_json_at(
    value: &serde_json::Value,
    limits: &ValueLimits,
    depth: usize,
    budget: &mut ConversionBudget,
) -> Result<HostValue, LuaHostError> {
    budget.charge_value(limits)?;
    match value {
        serde_json::Value::Null => Ok(HostValue::Null),
        serde_json::Value::Bool(value) => Ok(HostValue::Bool(*value)),
        serde_json::Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                return Ok(HostValue::Integer(integer));
            }
            match number.as_f64() {
                Some(float) if float.is_finite() => Ok(HostValue::Float(float)),
                _ => Err(LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    "a JSON number is outside the host value model",
                )),
            }
        }
        serde_json::Value::String(value) => {
            budget.charge_string(value, limits)?;
            Ok(HostValue::String(value.clone()))
        }
        serde_json::Value::Array(values) => {
            if depth >= limits.max_depth {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("JSON nesting exceeded {} levels", limits.max_depth),
                ));
            }
            if values.len() > limits.max_items {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("a JSON array exceeded {} entries", limits.max_items),
                ));
            }
            let mut converted = Vec::with_capacity(values.len());
            for value in values {
                converted.push(from_json_at(value, limits, depth + 1, budget)?);
            }
            Ok(HostValue::Array(converted))
        }
        serde_json::Value::Object(values) => {
            if depth >= limits.max_depth {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("JSON nesting exceeded {} levels", limits.max_depth),
                ));
            }
            if values.len() > limits.max_items {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueLimitExceeded,
                    format!("a JSON object exceeded {} entries", limits.max_items),
                ));
            }
            let mut converted = BTreeMap::new();
            for (key, value) in values {
                budget.charge_key(key, limits)?;
                let _previous =
                    converted.insert(key.clone(), from_json_at(value, limits, depth + 1, budget)?);
            }
            Ok(HostValue::Map(converted))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_values_round_trip_through_json() {
        let mut map = BTreeMap::new();
        let _ = map.insert("text".to_owned(), HostValue::String("hello".to_owned()));
        let _ = map.insert("count".to_owned(), HostValue::Integer(3));
        let value = HostValue::Map(map);
        let json = value.to_json();
        let limits = ValueLimits::default();
        assert_eq!(
            HostValue::from_json(&json, &limits).unwrap_or(HostValue::Null),
            value
        );
    }

    #[test]
    fn a_lua_cycle_is_rejected() {
        let lua = Lua::new();
        let value = lua
            .load("local t = {}; t.self = t; return t")
            .eval::<Value>()
            .unwrap_or(Value::Nil);
        let limits = ValueLimits::default();
        let error = match from_lua(value, &limits) {
            Ok(value) => panic!("expected a cycle error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);
    }

    #[test]
    fn a_mixed_table_is_rejected() {
        let lua = Lua::new();
        let value = lua
            .load("return { 'a', key = 'b' }")
            .eval::<Value>()
            .unwrap_or(Value::Nil);
        let limits = ValueLimits::default();
        let error = match from_lua(value, &limits) {
            Ok(value) => panic!("expected a mixed-table error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);
    }

    #[test]
    fn a_sparse_array_is_rejected() {
        let lua = Lua::new();
        let value = lua
            .load("local t = {}; t[2] = 'b'; return t")
            .eval::<Value>()
            .unwrap_or(Value::Nil);
        let limits = ValueLimits::default();
        let error = match from_lua(value, &limits) {
            Ok(value) => panic!("expected a sparse-array error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);
    }

    #[test]
    fn non_finite_numbers_are_rejected() {
        let lua = Lua::new();
        let value = lua.load("return 0/0").eval::<Value>().unwrap_or(Value::Nil);
        let limits = ValueLimits::default();
        let error = match from_lua(value, &limits) {
            Ok(value) => panic!("expected a non-finite error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);
    }

    #[test]
    fn host_value_validation_enforces_the_same_limits() {
        let limits = ValueLimits::new(2, 2, 4);
        let valid = HostValue::map([(
            "ok".to_owned(),
            HostValue::Array(vec![
                HostValue::Integer(1),
                HostValue::String("text".to_owned()),
            ]),
        )]);
        assert!(validate_host_value(&valid, &limits).is_ok());

        let invalid = [
            HostValue::Float(f64::NAN),
            HostValue::Float(f64::INFINITY),
            HostValue::String("12345".to_owned()),
            HostValue::Array(vec![HostValue::Null; 3]),
            HostValue::map([("12345".to_owned(), HostValue::Null)]),
            HostValue::Array(vec![HostValue::Array(vec![HostValue::Array(vec![
                HostValue::Null,
            ])])]),
        ];
        for value in invalid {
            let error = match validate_host_value(&value, &limits) {
                Ok(()) => panic!("expected a validation error for {value:?}"),
                Err(error) => error,
            };
            assert!(
                matches!(
                    error.code(),
                    LuaHostErrorCode::ValueInvalid | LuaHostErrorCode::ValueLimitExceeded
                ),
                "unexpected code for {value:?}: {error}"
            );
        }
    }

    #[test]
    fn depth_and_string_limits_are_enforced() {
        let lua = Lua::new();
        let deep = lua
            .load("return { a = { b = { c = 1 } } }")
            .eval::<Value>()
            .unwrap_or(Value::Nil);
        let limits = ValueLimits::new(2, 16, 16);
        let error = match from_lua(deep, &limits) {
            Ok(value) => panic!("expected a depth error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);

        let long = lua
            .load("return string.rep('a', 32)")
            .eval::<Value>()
            .unwrap_or(Value::Nil);
        let error = match from_lua(long, &limits) {
            Ok(value) => panic!("expected a string error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    }

    #[test]
    fn value_limits_reject_zero_whole_value_budgets() {
        for limits in [
            ValueLimits {
                max_total_values: 0,
                ..ValueLimits::default()
            },
            ValueLimits {
                max_total_string_bytes: 0,
                ..ValueLimits::default()
            },
        ] {
            let error = match limits.validate() {
                Ok(()) => panic!("zero whole-value budget must be rejected: {limits:?}"),
                Err(error) => error,
            };
            assert_eq!(error.code(), LuaHostErrorCode::InvalidConfig);
        }
    }

    #[test]
    fn shared_large_strings_are_rejected_by_the_total_string_byte_budget() {
        let lua = Lua::new();
        let value = lua
            .load(
                r#"
                local shared = string.rep('a', 1048576)
                local values = {}
                for index = 1, 4096 do
                    values[index] = shared
                end
                return values
                "#,
            )
            .eval::<Value>()
            .unwrap_or(Value::Nil);
        let limits = ValueLimits::default();
        let error = match from_lua(value, &limits) {
            Ok(value) => panic!("expected a total string budget error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
        assert!(
            error.message().contains("total budget"),
            "the total budget reason was lost: {}",
            error.message()
        );
    }

    #[test]
    fn a_shared_binary_dag_is_rejected_by_the_total_value_budget() {
        let lua = Lua::new();
        let value = lua
            .load(
                r#"
                local node = { leaf = 1 }
                for _ = 1, 15 do
                    node = { a = node, b = node }
                end
                return node
                "#,
            )
            .eval::<Value>()
            .unwrap_or(Value::Nil);
        let limits = ValueLimits::default();
        let error = match from_lua(value, &limits) {
            Ok(value) => panic!("expected a total value budget error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
        assert!(
            error.message().contains("total budget"),
            "the total budget reason was lost: {}",
            error.message()
        );
    }

    #[test]
    fn shared_references_within_budget_convert_as_independent_copies() {
        let lua = Lua::new();
        let value = lua
            .load(
                r#"
                local shared = { text = 'shared' }
                return { first = shared, second = shared }
                "#,
            )
            .eval::<Value>()
            .unwrap_or(Value::Nil);
        let shared = HostValue::map([("text".to_owned(), HostValue::String("shared".to_owned()))]);
        let expected = HostValue::map([
            ("first".to_owned(), shared.clone()),
            ("second".to_owned(), shared),
        ]);
        assert_eq!(
            from_lua(value, &ValueLimits::default()).unwrap_or(HostValue::Null),
            expected
        );
    }

    #[test]
    fn host_value_and_json_validation_enforce_the_whole_value_budgets() {
        let value_limits = ValueLimits {
            max_total_values: 2,
            ..ValueLimits::default()
        };
        let too_many = HostValue::Array(vec![HostValue::Null, HostValue::Null]);
        let error = match validate_host_value(&too_many, &value_limits) {
            Ok(()) => panic!("expected a total value budget error"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
        let json = serde_json::json!([null, null]);
        let error = match HostValue::from_json(&json, &value_limits) {
            Ok(value) => panic!("expected a JSON total value budget error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);

        let string_limits = ValueLimits {
            max_total_string_bytes: 3,
            ..ValueLimits::default()
        };
        let too_much_text = HostValue::map([("a".to_owned(), HostValue::String("abc".to_owned()))]);
        let error = match validate_host_value(&too_much_text, &string_limits) {
            Ok(()) => panic!("expected a total string budget error"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
        let json = serde_json::json!({"a": "abc"});
        let error = match HostValue::from_json(&json, &string_limits) {
            Ok(value) => panic!("expected a JSON total string budget error, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    }
}
