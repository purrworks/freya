//! Versioned `profile/v1` codec seam and closed JSON codec.
//!
//! Serialization lives at this config adapter boundary, not in the profile
//! store or merge services. [`ProfileCodec`] is the seam between an owned
//! [`ProfileStore`] snapshot and an encoded document; [`ProfileJsonCodec`]
//! implements the closed `profile/v1` JSON document format using
//! `serde_json`. The codec carries no credential fields: a model selection is
//! only a provider id and an opaque vendor model string, and unknown fields
//! such as credentials, endpoint URLs or vendor options are rejected
//! fail-closed.
//!
//! Decoding rejects malformed JSON, unknown or duplicated object fields, missing
//! fields, wrong value types, unsupported schema versions, duplicate profile
//! ids, duplicate app settings blocks, malformed identifiers, invalid model
//! selections, invalid app setting values that exceed the default
//! [`ValueLimits`](freya_lua_host::ValueLimits) and an active profile that is
//! not defined in the document. Encoding revalidates stored profiles and caps
//! the encoded document size. The format is plain JSON and deterministic:
//! profiles are emitted in ascending [`ProfileId`] order, app settings blocks
//! in ascending package id order and setting keys in sorted order.

use std::collections::BTreeSet;

use freya_lua_host::{HostValue, ValueLimits};
use serde_json::{Map, Value};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::manifest::{PackageId, SettingKey};

use super::identity::{ModelId, ModelSelection, ProfileId, ProfileName, ProviderId};
use super::protocol::ProfileVersion;
use super::schema::{Profile, ProfileAppSettings};
use super::store::ProfileStore;

const MAX_PROFILE_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;

/// Codec seam between a host profile store and an encoded configuration
/// document.
///
/// A codec owns only serialization and deserialization of `profile/v1` data.
/// It performs no filesystem I/O, executes no Lua or provider code, never
/// talks to the Host Capability Broker and never grants authority. Concrete
/// storage adapters compose a codec with a storage backend.
pub trait ProfileCodec {
    /// Encodes a profile store into a bounded document.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileInvalid`] when a stored profile is
    /// invalid, a value has no valid encoded representation or the encoded
    /// document exceeds the codec limit.
    fn encode(&self, store: &ProfileStore) -> Result<String, RuntimeError>;

    /// Decodes and validates a bounded profile document into a profile store.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileInvalid`] for malformed or unknown
    /// fields, duplicated object fields, wrong value types, invalid
    /// identifiers or values, duplicate profile ids, duplicate app blocks and
    /// an undefined active profile, and
    /// [`RuntimeErrorCode::ProfileUnsupported`] for an unsupported document
    /// schema version.
    fn decode(&self, source: &str) -> Result<ProfileStore, RuntimeError>;
}

/// Closed-schema JSON codec for `profile/v1` profile stores.
///
/// The encoded document is a JSON object with exactly these fields:
///
/// - `schema`: required string, currently `profile/v1`;
/// - `profiles`: required array of profile objects;
/// - `active_profile`: optional profile id string naming an entry in
///   `profiles`.
///
/// Each profile object carries required string `id` and `name`, optional
/// `model` object (`provider` and `model` strings only), optional `default_app`
/// package id string and optional `apps` array. Each app block carries required
/// `app_id` and `settings` object values using JSON-representable
/// [`HostValue`] shapes (`null`, booleans, numbers, strings, arrays and
/// objects). No other fields are accepted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProfileJsonCodec;

impl ProfileJsonCodec {
    /// Maximum UTF-8 byte length of an encoded profile document accepted or
    /// produced by this codec.
    pub const MAX_DOCUMENT_BYTES: usize = MAX_PROFILE_DOCUMENT_BYTES;

    /// Creates a JSON profile codec.
    pub const fn new() -> Self {
        Self
    }
}

impl ProfileCodec for ProfileJsonCodec {
    fn encode(&self, store: &ProfileStore) -> Result<String, RuntimeError> {
        let mut root = Map::new();
        let _previous = root.insert(
            "schema".to_owned(),
            Value::String(ProfileVersion::CURRENT.as_str().to_owned()),
        );
        if let Some(active) = store.active_profile_id() {
            let _previous = root.insert(
                "active_profile".to_owned(),
                Value::String(active.as_str().to_owned()),
            );
        }
        let mut profiles = Vec::new();
        for profile in store.list_profiles() {
            profiles.push(encode_profile(profile)?);
        }
        let _previous = root.insert("profiles".to_owned(), Value::Array(profiles));
        let mut encoded = serde_json::to_string_pretty(&Value::Object(root))
            .map_err(|error| invalid(format!("cannot encode profile document: {error}")))?;
        encoded.push('\n');
        if encoded.len() > Self::MAX_DOCUMENT_BYTES {
            return Err(invalid(format!(
                "encoded profile document exceeds the {} byte limit",
                Self::MAX_DOCUMENT_BYTES
            )));
        }
        Ok(encoded)
    }

    fn decode(&self, source: &str) -> Result<ProfileStore, RuntimeError> {
        if source.len() > Self::MAX_DOCUMENT_BYTES {
            return Err(invalid(format!(
                "profile document exceeds the {} byte limit",
                Self::MAX_DOCUMENT_BYTES
            )));
        }
        let value: Value = serde_json::from_str(source)
            .map_err(|error| invalid(format!("profile document is not valid JSON: {error}")))?;
        if let Some(duplicate) = find_duplicate_object_key(source) {
            return Err(invalid(format!(
                "profile document has duplicate field `{duplicate}`"
            )));
        }
        let mut root = into_object(value, "profile document")?;
        let schema = take_string(&mut root, "schema", "")?;
        if schema != ProfileVersion::CURRENT.as_str() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ProfileUnsupported,
                format!(
                    "unsupported profile document schema `{schema}`; expected `{}`",
                    ProfileVersion::CURRENT
                ),
            ));
        }
        let profiles_value = take_value(&mut root, "profiles", "")?;
        let active_value = root.remove("active_profile");
        if let Some(extra) = root.keys().next() {
            return Err(invalid(format!(
                "profile document has unknown field `{extra}`"
            )));
        }
        let profiles = match profiles_value {
            Value::Array(items) => items,
            other => {
                return Err(invalid(format!(
                    "field `profiles` must be an array, found {}",
                    value_kind(&other)
                )));
            }
        };
        let mut store = ProfileStore::new();
        for (index, item) in profiles.into_iter().enumerate() {
            let path = format!("profiles[{index}]");
            let profile = decode_profile(item, &path)?;
            store
                .insert_decoded(profile)
                .map_err(|error| with_context(&path, error))?;
        }
        if let Some(active_value) = active_value {
            let active = decode_profile_id(active_value, "active_profile")?;
            store.set_decoded_active(active)?;
        }
        Ok(store)
    }
}

fn encode_profile(profile: &Profile) -> Result<Value, RuntimeError> {
    profile.validate()?;
    let mut object = Map::new();
    let _previous = object.insert(
        "id".to_owned(),
        Value::String(profile.id().as_str().to_owned()),
    );
    let _previous = object.insert(
        "name".to_owned(),
        Value::String(profile.name().as_str().to_owned()),
    );
    if let Some(model) = profile.model() {
        let mut model_object = Map::new();
        let _previous = model_object.insert(
            "provider".to_owned(),
            Value::String(model.provider().as_str().to_owned()),
        );
        let _previous = model_object.insert(
            "model".to_owned(),
            Value::String(model.model().as_str().to_owned()),
        );
        let _previous = object.insert("model".to_owned(), Value::Object(model_object));
    }
    if let Some(app_id) = profile.default_app() {
        let _previous = object.insert(
            "default_app".to_owned(),
            Value::String(app_id.as_str().to_owned()),
        );
    }
    if !profile.app_settings().is_empty() {
        let mut apps = Vec::with_capacity(profile.app_settings().len());
        for settings in profile.app_settings() {
            let mut block = Map::new();
            let _previous = block.insert(
                "app_id".to_owned(),
                Value::String(settings.app_id().as_str().to_owned()),
            );
            let mut values = Map::new();
            for (key, value) in settings.values() {
                let _previous = values.insert(key.as_str().to_owned(), encode_host_value(value)?);
            }
            let _previous = block.insert("settings".to_owned(), Value::Object(values));
            apps.push(Value::Object(block));
        }
        let _previous = object.insert("apps".to_owned(), Value::Array(apps));
    }
    Ok(Value::Object(object))
}

fn encode_host_value(value: &HostValue) -> Result<Value, RuntimeError> {
    match value {
        HostValue::Null => Ok(Value::Null),
        HostValue::Bool(value) => Ok(Value::Bool(*value)),
        HostValue::Integer(value) => Ok(Value::Number((*value).into())),
        HostValue::Float(value) => {
            if !value.is_finite() {
                return Err(invalid("profile setting float must be finite"));
            }
            serde_json::Number::from_f64(*value)
                .map(Value::Number)
                .ok_or_else(|| invalid("profile setting float has no JSON representation"))
        }
        HostValue::String(value) => Ok(Value::String(value.clone())),
        HostValue::Array(values) => {
            let mut encoded = Vec::with_capacity(values.len());
            for value in values {
                encoded.push(encode_host_value(value)?);
            }
            Ok(Value::Array(encoded))
        }
        HostValue::Map(values) => {
            let mut encoded = Map::new();
            for (key, value) in values {
                let _previous = encoded.insert(key.clone(), encode_host_value(value)?);
            }
            Ok(Value::Object(encoded))
        }
    }
}

fn decode_profile(value: Value, path: &str) -> Result<Profile, RuntimeError> {
    let mut object = into_object(value, path)?;
    let id_text = take_string(&mut object, "id", path)?;
    let id = ProfileId::new(id_text).map_err(|error| field_error(error, path, "id"))?;
    let name_text = take_string(&mut object, "name", path)?;
    let name = ProfileName::new(name_text).map_err(|error| field_error(error, path, "name"))?;
    let model = match object.remove("model") {
        Some(value) => Some(decode_model_selection(value, &field_label(path, "model"))?),
        None => None,
    };
    let default_app = match object.remove("default_app") {
        Some(value) => Some(decode_package_id(value, &field_label(path, "default_app"))?),
        None => None,
    };
    let app_blocks = match object.remove("apps") {
        Some(Value::Array(items)) => {
            let mut blocks = Vec::with_capacity(items.len());
            for (index, item) in items.into_iter().enumerate() {
                blocks.push(decode_app_settings(item, &format!("{path}.apps[{index}]"))?);
            }
            blocks
        }
        Some(other) => {
            return Err(invalid(format!(
                "field `{path}.apps` must be an array, found {}",
                value_kind(&other)
            )));
        }
        None => Vec::new(),
    };
    if let Some(extra) = object.keys().next() {
        return Err(invalid(format!("`{path}` has unknown field `{extra}`")));
    }
    let mut profile = Profile::new(id, name);
    if let Some(model) = model {
        profile = profile.with_model(model);
    }
    if let Some(app_id) = default_app {
        profile = profile.with_default_app(app_id);
    }
    for block in app_blocks {
        profile = profile
            .with_app_settings(block)
            .map_err(|error| with_context(path, error))?;
    }
    profile
        .validate()
        .map_err(|error| with_context(path, error))?;
    Ok(profile)
}

fn decode_model_selection(value: Value, path: &str) -> Result<ModelSelection, RuntimeError> {
    let mut object = into_object(value, path)?;
    let provider_text = take_string(&mut object, "provider", path)?;
    let model_text = take_string(&mut object, "model", path)?;
    if let Some(extra) = object.keys().next() {
        return Err(invalid(format!("`{path}` has unknown field `{extra}`")));
    }
    let provider =
        ProviderId::new(provider_text).map_err(|error| field_error(error, path, "provider"))?;
    let model = ModelId::new(model_text).map_err(|error| field_error(error, path, "model"))?;
    let selection = ModelSelection::new(provider, model);
    selection
        .validate()
        .map_err(|error| with_context(path, error))?;
    Ok(selection)
}

fn decode_profile_id(value: Value, path: &str) -> Result<ProfileId, RuntimeError> {
    match value {
        Value::String(text) => ProfileId::new(text).map_err(|error| with_context(path, error)),
        other => Err(invalid(format!(
            "field `{path}` must be a string, found {}",
            value_kind(&other)
        ))),
    }
}

fn decode_package_id(value: Value, path: &str) -> Result<PackageId, RuntimeError> {
    match value {
        Value::String(text) => PackageId::new(text).map_err(|error| with_context(path, error)),
        other => Err(invalid(format!(
            "field `{path}` must be a string, found {}",
            value_kind(&other)
        ))),
    }
}

fn decode_app_settings(value: Value, path: &str) -> Result<ProfileAppSettings, RuntimeError> {
    let mut object = into_object(value, path)?;
    let app_id = decode_package_id(
        take_value(&mut object, "app_id", path)?,
        &field_label(path, "app_id"),
    )?;
    let settings_path = field_label(path, "settings");
    let settings_value = take_value(&mut object, "settings", path)?;
    if let Some(extra) = object.keys().next() {
        return Err(invalid(format!("`{path}` has unknown field `{extra}`")));
    }
    let settings_object = into_object(settings_value, &settings_path)?;
    let limits = ValueLimits::default();
    let mut entries: Vec<(SettingKey, HostValue)> = Vec::with_capacity(settings_object.len());
    for (key_text, value) in settings_object {
        let entry_path = format!("{settings_path}.{key_text}");
        let key = SettingKey::new(key_text).map_err(|error| with_context(&entry_path, error))?;
        let host_value = HostValue::from_json(&value, &limits).map_err(|error| {
            invalid(format!(
                "field `{entry_path}` is not a valid bounded host value: {error}"
            ))
        })?;
        entries.push((key, host_value));
    }
    ProfileAppSettings::new(app_id, entries).map_err(|error| with_context(path, error))
}

fn into_object(value: Value, path: &str) -> Result<Map<String, Value>, RuntimeError> {
    match value {
        Value::Object(object) => Ok(object),
        other => Err(invalid(format!(
            "`{path}` must be an object, found {}",
            value_kind(&other)
        ))),
    }
}

fn take_value(
    object: &mut Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Value, RuntimeError> {
    object
        .remove(key)
        .ok_or_else(|| invalid(format!("field `{}` is required", field_label(path, key))))
}

fn take_string(
    object: &mut Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<String, RuntimeError> {
    let label = field_label(path, key);
    match take_value(object, key, path)? {
        Value::String(value) => Ok(value),
        other => Err(invalid(format!(
            "field `{label}` must be a string, found {}",
            value_kind(&other)
        ))),
    }
}

fn field_label(path: &str, field: &str) -> String {
    if path.is_empty() {
        field.to_owned()
    } else {
        format!("{path}.{field}")
    }
}

fn find_duplicate_object_key(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let mut index = 0usize;
    let mut duplicate = None;
    match scan_json_value(bytes, source, &mut index, &mut duplicate) {
        Ok(()) => duplicate,
        Err(()) => None,
    }
}

fn scan_json_value(
    bytes: &[u8],
    source: &str,
    index: &mut usize,
    duplicate: &mut Option<String>,
) -> Result<(), ()> {
    skip_json_whitespace(bytes, index);
    match bytes.get(*index).copied().ok_or(())? {
        b'{' => {
            *index += 1;
            skip_json_whitespace(bytes, index);
            if bytes.get(*index) == Some(&b'}') {
                *index += 1;
                return Ok(());
            }
            let mut seen = BTreeSet::new();
            loop {
                skip_json_whitespace(bytes, index);
                let key = scan_json_string(bytes, source, index)?;
                if !seen.insert(key.clone()) && duplicate.is_none() {
                    *duplicate = Some(key);
                }
                skip_json_whitespace(bytes, index);
                if bytes.get(*index) != Some(&b':') {
                    return Err(());
                }
                *index += 1;
                scan_json_value(bytes, source, index, duplicate)?;
                skip_json_whitespace(bytes, index);
                match bytes.get(*index) {
                    Some(b',') => *index += 1,
                    Some(b'}') => {
                        *index += 1;
                        return Ok(());
                    }
                    _ => return Err(()),
                }
            }
        }
        b'[' => {
            *index += 1;
            skip_json_whitespace(bytes, index);
            if bytes.get(*index) == Some(&b']') {
                *index += 1;
                return Ok(());
            }
            loop {
                scan_json_value(bytes, source, index, duplicate)?;
                skip_json_whitespace(bytes, index);
                match bytes.get(*index) {
                    Some(b',') => *index += 1,
                    Some(b']') => {
                        *index += 1;
                        return Ok(());
                    }
                    _ => return Err(()),
                }
            }
        }
        b'"' => {
            let _ = scan_json_string(bytes, source, index)?;
            Ok(())
        }
        _ => {
            let start = *index;
            while let Some(&byte) = bytes.get(*index) {
                if matches!(byte, b',' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                *index += 1;
            }
            if *index == start {
                return Err(());
            }
            Ok(())
        }
    }
}

fn scan_json_string(bytes: &[u8], source: &str, index: &mut usize) -> Result<String, ()> {
    if bytes.get(*index) != Some(&b'"') {
        return Err(());
    }
    let start = *index;
    *index += 1;
    while let Some(&byte) = bytes.get(*index) {
        *index += 1;
        if byte == b'\\' {
            if *index >= bytes.len() {
                return Err(());
            }
            *index += 1;
        } else if byte == b'"' {
            let token = source.get(start..*index).ok_or(())?;
            return serde_json::from_str::<String>(token).map_err(|_| ());
        }
    }
    Err(())
}

fn skip_json_whitespace(bytes: &[u8], index: &mut usize) {
    while let Some(&byte) = bytes.get(*index) {
        if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
            *index += 1;
        } else {
            break;
        }
    }
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn field_error(error: RuntimeError, path: &str, field: &str) -> RuntimeError {
    with_context(&field_label(path, field), error)
}

fn with_context(context: &str, error: RuntimeError) -> RuntimeError {
    let code = match error.code() {
        RuntimeErrorCode::InvalidArgument => RuntimeErrorCode::ProfileInvalid,
        code => code,
    };
    RuntimeError::new(code, format!("{context}: {}", error.message()))
}

fn invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ProfileInvalid, message)
}
