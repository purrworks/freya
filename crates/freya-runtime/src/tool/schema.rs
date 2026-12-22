//! Closed, fail-closed JSON Schema validation for guarded tool arguments.
//!
//! Registered Lua tools declare their argument contract as a JSON Schema
//! object in [`ToolDefinition::input_schema`](purr_kit::message::ToolDefinition).
//! The guarded dispatcher validates every argument object against that schema
//! **before** any Lua callback runs. This module implements a deliberately
//! small, closed subset sufficient for the tools Freya registers:
//!
//! - `type`: `object`, `array`, `string`, `integer`, `number` or `boolean`;
//! - `properties`: per-property schemas for objects;
//! - `required`: required property names for objects;
//! - `additionalProperties`: `true` (the default) or `false` for objects;
//! - `items`: one element schema for arrays;
//! - `enum`: an array of allowed JSON values.
//!
//! Any unknown keyword, malformed keyword value, unsupported type, schema that
//! pairs object keywords with a non-object type (or array keywords with a
//! non-array type) or schema over the documented depth/key/size bounds is
//! rejected fail-closed. No unsupported JSON Schema feature falls back to
//! permissive validation. JSON nesting and item counts in arguments are
//! bounded as well, so validation itself is bounded even for hostile input.
//! `null` is not a supported `type`; it can only appear as one exact `enum`
//! member.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde_json::Value;

/// Maximum nesting depth of a tool input schema. The root object is depth 0.
pub(crate) const MAX_SCHEMA_DEPTH: usize = 16;
/// Maximum number of keywords in one schema object.
pub(crate) const MAX_SCHEMA_KEYWORDS: usize = 8;
/// Maximum number of property schemas in one `properties` object.
pub(crate) const MAX_SCHEMA_PROPERTIES: usize = 128;
/// Maximum number of names in one `required` array.
pub(crate) const MAX_SCHEMA_REQUIRED: usize = 128;
/// Maximum number of values in one `enum` array.
pub(crate) const MAX_SCHEMA_ENUM_VALUES: usize = 128;
/// Maximum UTF-8 byte length of one property or required name.
pub(crate) const MAX_SCHEMA_NAME_BYTES: usize = 256;
/// Maximum serialized UTF-8 byte length of one `enum` value.
pub(crate) const MAX_SCHEMA_ENUM_VALUE_BYTES: usize = 4096;
/// Maximum total schema nodes parsed for one tool.
pub(crate) const MAX_SCHEMA_NODES: usize = 2048;
/// Maximum argument nesting depth visited while validating against a schema.
pub(crate) const MAX_ARGUMENT_DEPTH: usize = 32;
/// Maximum object keys or array items checked in one argument value.
pub(crate) const MAX_ARGUMENT_ITEMS: usize = 4096;

/// A malformed or unsupported tool input schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToolSchemaError {
    path: String,
    message: String,
}

impl ToolSchemaError {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }

    /// Returns the schema path where parsing failed.
    #[cfg(test)]
    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    /// Returns the human-readable failure reason.
    #[cfg(test)]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ToolSchemaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "at `{}`: {}", self.path, self.message)
    }
}

/// One argument value that failed schema validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToolArgumentError {
    path: String,
    message: String,
}

impl ToolArgumentError {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }

    /// Returns the argument path that failed validation, such as `$.text`.
    #[cfg(test)]
    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    /// Returns the human-readable failure reason.
    #[cfg(test)]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ToolArgumentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "at `{}`: {}", self.path, self.message)
    }
}

/// One validated tool input schema compiled from its JSON value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ToolInputSchema {
    root: SchemaNode,
}

impl ToolInputSchema {
    /// Parses and validates a closed JSON Schema subset from `schema`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolSchemaError`] when `schema` is not an object, uses an
    /// unsupported keyword or type, pairs keywords with an incompatible type,
    /// has a malformed keyword value, or exceeds a schema bound.
    pub(crate) fn parse(schema: &Value) -> Result<Self, ToolSchemaError> {
        if !schema.is_object() {
            return Err(ToolSchemaError::new(
                "$",
                "a tool input schema must be a JSON object",
            ));
        }
        let mut parser = SchemaParser { nodes: 0 };
        let root = parser.node(schema, "$", 0)?;
        if !matches!(root.kind, None | Some(SchemaType::Object)) {
            return Err(ToolSchemaError::new(
                "$.type",
                "the root tool input schema must describe an object because tool arguments are a JSON object",
            ));
        }
        Ok(Self { root })
    }

    /// Validates one JSON argument value against the schema.
    ///
    /// # Errors
    ///
    /// Returns [`ToolArgumentError`] naming the failing path and rule when the
    /// value is not an object, violates a type, enum, required,
    /// `additionalProperties` or item rule, or exceeds an argument bound.
    pub(crate) fn validate(&self, arguments: &Value) -> Result<(), ToolArgumentError> {
        if !arguments.is_object() {
            return Err(ToolArgumentError::new(
                "$",
                format!(
                    "tool arguments must be a JSON object, got {}",
                    json_type_name(arguments)
                ),
            ));
        }
        self.root.validate(arguments, "$", 0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SchemaType {
    Object,
    Array,
    String,
    Integer,
    Number,
    Boolean,
}

impl SchemaType {
    fn parse(value: &Value, path: &str) -> Result<Self, ToolSchemaError> {
        let name = value.as_str().ok_or_else(|| {
            ToolSchemaError::new(path, "`type` must be a string naming a supported type")
        })?;
        match name {
            "object" => Ok(Self::Object),
            "array" => Ok(Self::Array),
            "string" => Ok(Self::String),
            "integer" => Ok(Self::Integer),
            "number" => Ok(Self::Number),
            "boolean" => Ok(Self::Boolean),
            other => Err(ToolSchemaError::new(
                path,
                format!(
                    "unsupported schema type `{other}`; supported types are object, array, string, integer, number and boolean"
                ),
            )),
        }
    }

    const fn describe(self) -> &'static str {
        match self {
            Self::Object => "object",
            Self::Array => "array",
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
        }
    }

    fn matches(self, value: &Value) -> bool {
        match self {
            Self::Object => value.is_object(),
            Self::Array => value.is_array(),
            Self::String => value.is_string(),
            Self::Integer => is_integer_number(value),
            Self::Number => value.is_number(),
            Self::Boolean => value.is_boolean(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct SchemaNode {
    kind: Option<SchemaType>,
    properties: BTreeMap<String, SchemaNode>,
    required: BTreeSet<String>,
    items: Option<Box<SchemaNode>>,
    enumeration: Option<Vec<Value>>,
    additional_properties: bool,
}

impl SchemaNode {
    fn validate(&self, value: &Value, path: &str, depth: usize) -> Result<(), ToolArgumentError> {
        if depth > MAX_ARGUMENT_DEPTH {
            return Err(ToolArgumentError::new(
                path,
                format!("argument nesting exceeded {MAX_ARGUMENT_DEPTH} levels"),
            ));
        }
        if let Some(kind) = self.kind {
            if !kind.matches(value) {
                return Err(ToolArgumentError::new(
                    path,
                    format!(
                        "expected {}, got {}",
                        kind.describe(),
                        json_type_name(value)
                    ),
                ));
            }
        }
        if let Some(allowed) = &self.enumeration {
            if !allowed.iter().any(|candidate| candidate == value) {
                return Err(ToolArgumentError::new(
                    path,
                    "value is not one of the allowed enum values",
                ));
            }
        }
        match value {
            Value::Object(map) => {
                if map.len() > MAX_ARGUMENT_ITEMS {
                    return Err(ToolArgumentError::new(
                        path,
                        format!("object exceeded {MAX_ARGUMENT_ITEMS} entries"),
                    ));
                }
                if self.kind == Some(SchemaType::Object) {
                    for required in &self.required {
                        if !map.contains_key(required) {
                            return Err(ToolArgumentError::new(
                                path,
                                format!("missing required property `{required}`"),
                            ));
                        }
                    }
                    for (key, member) in map {
                        if let Some(child) = self.properties.get(key) {
                            let child_path = property_path(path, key);
                            child.validate(member, &child_path, depth + 1)?;
                        } else if !self.additional_properties {
                            return Err(ToolArgumentError::new(
                                path,
                                format!(
                                    "property `{key}` is not allowed because additionalProperties is false"
                                ),
                            ));
                        }
                    }
                }
            }
            Value::Array(items) => {
                if items.len() > MAX_ARGUMENT_ITEMS {
                    return Err(ToolArgumentError::new(
                        path,
                        format!("array exceeded {MAX_ARGUMENT_ITEMS} entries"),
                    ));
                }
                if let Some(item_schema) = &self.items {
                    for (index, item) in items.iter().enumerate() {
                        item_schema.validate(item, &format!("{path}[{index}]"), depth + 1)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

struct SchemaParser {
    nodes: usize,
}

impl SchemaParser {
    fn node(
        &mut self,
        value: &Value,
        path: &str,
        depth: usize,
    ) -> Result<SchemaNode, ToolSchemaError> {
        if depth > MAX_SCHEMA_DEPTH {
            return Err(ToolSchemaError::new(
                path,
                format!("schema nesting exceeded {MAX_SCHEMA_DEPTH} levels"),
            ));
        }
        self.nodes += 1;
        if self.nodes > MAX_SCHEMA_NODES {
            return Err(ToolSchemaError::new(
                path,
                format!("schema exceeded {MAX_SCHEMA_NODES} total nodes"),
            ));
        }
        let map = value
            .as_object()
            .ok_or_else(|| ToolSchemaError::new(path, "a schema node must be a JSON object"))?;
        if map.len() > MAX_SCHEMA_KEYWORDS {
            return Err(ToolSchemaError::new(
                path,
                format!("schema object exceeded {MAX_SCHEMA_KEYWORDS} keywords"),
            ));
        }
        let mut type_value: Option<&Value> = None;
        let mut properties_value: Option<&Value> = None;
        let mut required_value: Option<&Value> = None;
        let mut items_value: Option<&Value> = None;
        let mut enum_value: Option<&Value> = None;
        let mut additional_value: Option<&Value> = None;
        for (keyword, keyword_value) in map {
            let slot = match keyword.as_str() {
                "type" => &mut type_value,
                "properties" => &mut properties_value,
                "required" => &mut required_value,
                "items" => &mut items_value,
                "enum" => &mut enum_value,
                "additionalProperties" => &mut additional_value,
                other => {
                    return Err(ToolSchemaError::new(
                        path,
                        format!(
                            "unsupported schema keyword `{other}`; supported keywords are type, properties, required, items, enum and additionalProperties"
                        ),
                    ))
                }
            };
            if slot.replace(keyword_value).is_some() {
                return Err(ToolSchemaError::new(
                    path,
                    format!("duplicate schema keyword `{keyword}`"),
                ));
            }
        }
        let kind = match type_value {
            Some(value) => Some(SchemaType::parse(value, &child_path(path, "type"))?),
            None => None,
        };
        let has_object_keywords =
            properties_value.is_some() || required_value.is_some() || additional_value.is_some();
        if has_object_keywords && kind != Some(SchemaType::Object) {
            return Err(ToolSchemaError::new(
                path,
                "properties, required and additionalProperties require `type` to be `object`",
            ));
        }
        if items_value.is_some() && kind != Some(SchemaType::Array) {
            return Err(ToolSchemaError::new(
                path,
                "items requires `type` to be `array`",
            ));
        }
        let mut properties = BTreeMap::new();
        if let Some(value) = properties_value {
            let entries = value.as_object().ok_or_else(|| {
                ToolSchemaError::new(
                    child_path(path, "properties"),
                    "`properties` must be a JSON object mapping names to schemas",
                )
            })?;
            if entries.len() > MAX_SCHEMA_PROPERTIES {
                return Err(ToolSchemaError::new(
                    child_path(path, "properties"),
                    format!("`properties` may declare at most {MAX_SCHEMA_PROPERTIES} properties"),
                ));
            }
            for (name, schema) in entries {
                validate_schema_name(name, &child_path(path, "properties"))?;
                let property_schema_path = format!("{}.properties{}", path, property_suffix(name));
                let child = self.node(schema, &property_schema_path, depth + 1)?;
                let _previous = properties.insert(name.clone(), child);
            }
        }
        let mut required = BTreeSet::new();
        if let Some(value) = required_value {
            let names = value.as_array().ok_or_else(|| {
                ToolSchemaError::new(
                    child_path(path, "required"),
                    "`required` must be an array of property names",
                )
            })?;
            if names.len() > MAX_SCHEMA_REQUIRED {
                return Err(ToolSchemaError::new(
                    child_path(path, "required"),
                    format!("`required` may name at most {MAX_SCHEMA_REQUIRED} properties"),
                ));
            }
            for name in names {
                let name = name.as_str().ok_or_else(|| {
                    ToolSchemaError::new(
                        child_path(path, "required"),
                        "`required` entries must be strings",
                    )
                })?;
                validate_schema_name(name, &child_path(path, "required"))?;
                if !required.insert(name.to_owned()) {
                    return Err(ToolSchemaError::new(
                        child_path(path, "required"),
                        format!("duplicate required property `{name}`"),
                    ));
                }
            }
        }
        let items = match items_value {
            Some(value) => Some(Box::new(self.node(
                value,
                &child_path(path, "items"),
                depth + 1,
            )?)),
            None => None,
        };
        let enumeration = match enum_value {
            Some(value) => Some(parse_enum(value, &child_path(path, "enum"))?),
            None => None,
        };
        let additional_properties = match additional_value {
            Some(Value::Bool(allow)) => *allow,
            Some(_) => {
                return Err(ToolSchemaError::new(
                    child_path(path, "additionalProperties"),
                    "`additionalProperties` must be a boolean in the supported schema subset",
                ))
            }
            None => true,
        };
        Ok(SchemaNode {
            kind,
            properties,
            required,
            items,
            enumeration,
            additional_properties,
        })
    }
}

fn parse_enum(value: &Value, path: &str) -> Result<Vec<Value>, ToolSchemaError> {
    let entries = value
        .as_array()
        .ok_or_else(|| ToolSchemaError::new(path, "`enum` must be an array of allowed values"))?;
    if entries.is_empty() {
        return Err(ToolSchemaError::new(
            path,
            "`enum` must contain at least one allowed value",
        ));
    }
    if entries.len() > MAX_SCHEMA_ENUM_VALUES {
        return Err(ToolSchemaError::new(
            path,
            format!("`enum` may contain at most {MAX_SCHEMA_ENUM_VALUES} values"),
        ));
    }
    for entry in entries {
        if value_depth(entry, 0) > MAX_SCHEMA_DEPTH {
            return Err(ToolSchemaError::new(
                path,
                format!("an enum value exceeded {MAX_SCHEMA_DEPTH} nesting levels"),
            ));
        }
        let encoded = serde_json::to_vec(entry).map_err(|error| {
            ToolSchemaError::new(path, format!("an enum value is not valid JSON: {error}"))
        })?;
        if encoded.len() > MAX_SCHEMA_ENUM_VALUE_BYTES {
            return Err(ToolSchemaError::new(
                path,
                format!("an enum value exceeded {MAX_SCHEMA_ENUM_VALUE_BYTES} bytes"),
            ));
        }
    }
    Ok(entries.clone())
}

fn validate_schema_name(name: &str, path: &str) -> Result<(), ToolSchemaError> {
    if name.is_empty() {
        return Err(ToolSchemaError::new(
            path,
            "a property name must not be empty",
        ));
    }
    if name.len() > MAX_SCHEMA_NAME_BYTES {
        return Err(ToolSchemaError::new(
            path,
            format!("a property name exceeded {MAX_SCHEMA_NAME_BYTES} bytes"),
        ));
    }
    Ok(())
}

fn value_depth(value: &Value, depth: usize) -> usize {
    if depth > MAX_SCHEMA_DEPTH {
        return depth;
    }
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| value_depth(item, depth + 1))
            .max()
            .unwrap_or(depth),
        Value::Object(map) => map
            .values()
            .map(|member| value_depth(member, depth + 1))
            .max()
            .unwrap_or(depth),
        _ => depth,
    }
}

fn is_integer_number(value: &Value) -> bool {
    match value {
        Value::Number(number) => {
            number.is_i64()
                || number.is_u64()
                || number
                    .as_f64()
                    .is_some_and(|value| value.is_finite() && value.fract() == 0.0)
        }
        _ => false,
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if is_integer_number(&Value::Number(number.clone())) => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn child_path(path: &str, name: &str) -> String {
    format!("{path}{}", property_suffix(name))
}

fn property_suffix(name: &str) -> String {
    if name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        && !name.is_empty()
    {
        format!(".{name}")
    } else {
        format!("[{name:?}]")
    }
}

fn property_path(base: &str, name: &str) -> String {
    format!("{base}{}", property_suffix(name))
}
