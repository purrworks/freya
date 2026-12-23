//! Unit tests for the guarded tool input-schema subset.

use serde_json::{json, Map, Value};

use super::schema::{
    ToolArgumentError, ToolInputSchema, ToolSchemaError, MAX_ARGUMENT_ITEMS, MAX_SCHEMA_DEPTH,
    MAX_SCHEMA_ENUM_VALUES, MAX_SCHEMA_KEYWORDS, MAX_SCHEMA_NAME_BYTES, MAX_SCHEMA_PROPERTIES,
    MAX_SCHEMA_REQUIRED,
};

fn expect_schema_ok(schema: Value) -> ToolInputSchema {
    match ToolInputSchema::parse(&schema) {
        Ok(parsed) => parsed,
        Err(error) => panic!("expected a valid schema, got {error}"),
    }
}

fn expect_schema_err(schema: Value) -> ToolSchemaError {
    match ToolInputSchema::parse(&schema) {
        Ok(_) => panic!("expected the schema to be rejected: {schema}"),
        Err(error) => error,
    }
}

fn expect_valid(schema: &ToolInputSchema, arguments: &Value) {
    if let Err(error) = schema.validate(arguments) {
        panic!("expected valid arguments, got {error}");
    }
}

fn expect_invalid(schema: &ToolInputSchema, arguments: &Value) -> ToolArgumentError {
    match schema.validate(arguments) {
        Ok(()) => panic!("expected invalid arguments: {arguments}"),
        Err(error) => error,
    }
}

fn valid_contract_schema() -> ToolInputSchema {
    expect_schema_ok(json!({
        "type": "object",
        "properties": {
            "text": { "type": "string" },
            "count": { "type": "integer" },
            "ratio": { "type": "number" },
            "enabled": { "type": "boolean" },
            "mode": { "type": "string", "enum": ["read", "write"] },
            "tags": {
                "type": "array",
                "items": { "type": "string" }
            },
            "nested": {
                "type": "object",
                "properties": { "flag": { "type": "boolean" } },
                "required": ["flag"],
                "additionalProperties": false
            }
        },
        "required": ["text", "mode"],
        "additionalProperties": false
    }))
}

#[test]
fn closed_schema_validates_objects_arrays_enums_and_additional_properties() {
    let schema = valid_contract_schema();
    expect_valid(
        &schema,
        &json!({
            "text": "hello",
            "count": 2,
            "ratio": 1.5,
            "enabled": true,
            "mode": "read",
            "tags": ["a", "b"],
            "nested": { "flag": false }
        }),
    );

    let missing = expect_invalid(&schema, &json!({ "mode": "read" }));
    assert_eq!(missing.path(), "$");
    assert!(missing
        .message()
        .contains("missing required property `text`"));

    let extra = expect_invalid(
        &schema,
        &json!({ "text": "hello", "mode": "read", "extra": true }),
    );
    assert_eq!(extra.path(), "$");
    assert!(extra.message().contains("additionalProperties is false"));

    let wrong_type = expect_invalid(&schema, &json!({ "text": 7, "mode": "read" }));
    assert_eq!(wrong_type.path(), "$.text");
    assert!(wrong_type
        .message()
        .contains("expected string, got integer"));

    let bad_enum = expect_invalid(&schema, &json!({ "text": "hello", "mode": "delete" }));
    assert_eq!(bad_enum.path(), "$.mode");
    assert!(bad_enum.message().contains("enum"));

    let bad_item = expect_invalid(
        &schema,
        &json!({ "text": "hello", "mode": "read", "tags": ["a", 3] }),
    );
    assert_eq!(bad_item.path(), "$.tags[1]");
    assert!(bad_item.message().contains("expected string, got integer"));

    let nested_extra = expect_invalid(
        &schema,
        &json!({
            "text": "hello",
            "mode": "read",
            "nested": { "flag": true, "other": false }
        }),
    );
    assert_eq!(nested_extra.path(), "$.nested");
    assert!(nested_extra
        .message()
        .contains("additionalProperties is false"));

    let nested_missing = expect_invalid(
        &schema,
        &json!({ "text": "hello", "mode": "read", "nested": {} }),
    );
    assert_eq!(nested_missing.path(), "$.nested");
    assert!(nested_missing.message().contains("`flag`"));
}

#[test]
fn integer_and_number_types_distinguish_fractional_values() {
    let schema = expect_schema_ok(json!({
        "type": "object",
        "properties": {
            "count": { "type": "integer" },
            "ratio": { "type": "number" }
        }
    }));
    expect_valid(&schema, &json!({ "count": 1, "ratio": 1.5 }));
    expect_valid(&schema, &json!({ "count": 1.0, "ratio": 2 }));
    let fractional = expect_invalid(&schema, &json!({ "count": 1.5 }));
    assert_eq!(fractional.path(), "$.count");
    let text = expect_invalid(&schema, &json!({ "ratio": "1" }));
    assert_eq!(text.path(), "$.ratio");
}

#[test]
fn non_object_arguments_and_empty_schema_are_handled_fail_closed() {
    let schema = expect_schema_ok(json!({ "type": "object" }));
    expect_valid(&schema, &json!({}));
    expect_valid(&schema, &json!({ "anything": [1, 2, 3] }));
    let not_object = expect_invalid(&schema, &json!(["a"]));
    assert_eq!(not_object.path(), "$");
    assert!(not_object.message().contains("JSON object"));

    let empty = expect_schema_ok(json!({}));
    expect_valid(&empty, &json!({ "anything": true }));

    let non_object_schema = expect_schema_err(json!("object"));
    assert_eq!(non_object_schema.path(), "$");

    let root_array = expect_schema_err(json!({
        "type": "array",
        "items": { "type": "string" }
    }));
    assert_eq!(root_array.path(), "$.type");
}

#[test]
fn unsupported_and_malformed_schemas_fail_closed() {
    let unsupported_keyword = expect_schema_err(json!({
        "type": "object",
        "properties": { "text": { "type": "string", "pattern": ".*" } }
    }));
    assert_eq!(unsupported_keyword.path(), "$.properties.text");
    assert!(unsupported_keyword.message().contains("pattern"));

    let unsupported_type = expect_schema_err(json!({
        "type": "object",
        "properties": { "value": { "type": "null" } }
    }));
    assert_eq!(unsupported_type.path(), "$.properties.value.type");
    assert!(unsupported_type.message().contains("null"));

    let bad_type_shape = expect_schema_err(json!({
        "type": "object",
        "properties": { "value": { "type": ["string", "number"] } }
    }));
    assert!(bad_type_shape.message().contains("string"));

    let properties_without_object = expect_schema_err(json!({
        "properties": { "text": { "type": "string" } }
    }));
    assert!(properties_without_object
        .message()
        .contains("require `type` to be `object`"));

    let items_without_array = expect_schema_err(json!({
        "type": "object",
        "items": { "type": "string" }
    }));
    assert!(items_without_array.message().contains("array"));

    let bad_required = expect_schema_err(json!({
        "type": "object",
        "required": "text"
    }));
    assert!(bad_required.message().contains("array"));

    let duplicate_required = expect_schema_err(json!({
        "type": "object",
        "required": ["text", "text"]
    }));
    assert!(duplicate_required.message().contains("duplicate"));

    let empty_property = expect_schema_err(json!({
        "type": "object",
        "properties": { "": { "type": "string" } }
    }));
    assert!(empty_property.message().contains("empty"));

    let bad_additional = expect_schema_err(json!({
        "type": "object",
        "additionalProperties": { "type": "string" }
    }));
    assert!(bad_additional.message().contains("boolean"));

    let empty_enum = expect_schema_err(json!({
        "type": "object",
        "properties": { "mode": { "type": "string", "enum": [] } }
    }));
    assert!(empty_enum.message().contains("at least one"));

    let wrong_enum = expect_schema_err(json!({
        "type": "object",
        "properties": { "mode": { "enum": "read" } }
    }));
    assert!(wrong_enum.message().contains("array"));
}

#[test]
fn schema_bounds_depth_properties_required_enum_and_names() {
    let mut deep = json!({ "type": "object" });
    for _ in 0..=MAX_SCHEMA_DEPTH {
        deep = json!({
            "type": "object",
            "properties": { "nested": deep }
        });
    }
    let too_deep = expect_schema_err(deep);
    assert!(too_deep.message().contains("nesting"));

    let mut many_keywords = Map::new();
    for index in 0..=MAX_SCHEMA_KEYWORDS {
        let _previous = many_keywords.insert(format!("k{index}"), json!(true));
    }
    let too_many_keywords = expect_schema_err(Value::Object(many_keywords));
    assert!(too_many_keywords.message().contains("keywords"));

    let mut properties = Map::new();
    for index in 0..=MAX_SCHEMA_PROPERTIES {
        let _previous = properties.insert(format!("p{index}"), json!({ "type": "string" }));
    }
    let too_many_properties = expect_schema_err(json!({
        "type": "object",
        "properties": properties
    }));
    assert!(too_many_properties.message().contains("properties"));

    let long_required: Vec<Value> = (0..=MAX_SCHEMA_REQUIRED)
        .map(|index| json!(format!("r{index}")))
        .collect();
    let too_many_required = expect_schema_err(json!({
        "type": "object",
        "required": long_required
    }));
    assert!(too_many_required.message().contains("required"));

    let long_enum: Vec<Value> = (0..=MAX_SCHEMA_ENUM_VALUES)
        .map(|index| json!(index))
        .collect();
    let too_many_enum = expect_schema_err(json!({
        "type": "object",
        "properties": { "mode": { "enum": long_enum } }
    }));
    assert!(too_many_enum.message().contains("enum"));

    let long_name = "a".repeat(MAX_SCHEMA_NAME_BYTES + 1);
    let too_long_name = expect_schema_err(json!({
        "type": "object",
        "properties": { long_name: { "type": "string" } }
    }));
    assert!(too_long_name.message().contains("property name"));
}

#[test]
fn argument_bounds_reject_oversized_arrays_objects_and_deep_values() {
    let array_schema = expect_schema_ok(json!({
        "type": "object",
        "properties": { "items": { "type": "array", "items": { "type": "integer" } } }
    }));
    let oversized: Vec<Value> = (0..=MAX_ARGUMENT_ITEMS).map(|index| json!(index)).collect();
    let rejected = expect_invalid(&array_schema, &json!({ "items": oversized }));
    assert!(rejected.message().contains("array exceeded"));

    let object_schema = expect_schema_ok(json!({ "type": "object" }));
    let mut oversized_object = Map::new();
    for index in 0..=MAX_ARGUMENT_ITEMS {
        let _previous = oversized_object.insert(format!("k{index}"), json!(index));
    }
    let rejected = expect_invalid(&object_schema, &Value::Object(oversized_object));
    assert!(rejected.message().contains("object exceeded"));
}
