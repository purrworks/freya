//! Known app configuration schemas used to validate profile app settings.
//!
//! A manifest `manifest/v1` [`ConfigSchema`] declares the bounded setting keys
//! and value kinds an app expects. [`AppConfigSchemas`] collects the schemas
//! known to the host so the profile store and profile resolver can validate
//! app-scoped settings where a schema is known. It stores no values, grants no
//! authority and defines no app-specific setting meaning or settings UI.

use std::collections::BTreeMap;

use freya_lua_host::HostValue;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::manifest::{ConfigSchema, PackageId, SettingKey, SettingKind};

use super::schema::ProfileAppSettings;

/// Catalog of known app manifest config schemas keyed by package id.
///
/// The catalog is host-side manifest knowledge: it maps an app package to its
/// declared [`ConfigSchema`] so profile app settings can be checked against
/// declared keys and [`SettingKind`]s. Registration rejects a duplicate app
/// package id instead of silently replacing another schema. The catalog never
/// interprets a setting's meaning, never opens a settings UI and never grants
/// a capability; profile values stay app data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppConfigSchemas {
    schemas: BTreeMap<PackageId, ConfigSchema>,
}

impl AppConfigSchemas {
    /// Creates an empty catalog with no known app schemas.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the config schema for one app package.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileInvalid`] when a schema for the same
    /// app package is already registered.
    pub fn insert(&mut self, app_id: PackageId, schema: ConfigSchema) -> Result<(), RuntimeError> {
        if self.schemas.contains_key(&app_id) {
            return Err(invalid(format!(
                "config schema for app `{app_id}` is already registered"
            )));
        }
        let _previous = self.schemas.insert(app_id, schema);
        Ok(())
    }

    /// Returns the known config schema for `app_id`, if registered.
    pub fn schema(&self, app_id: &PackageId) -> Option<&ConfigSchema> {
        self.schemas.get(app_id)
    }

    /// Returns whether no app config schema is registered.
    pub fn is_empty(&self) -> bool {
        self.schemas.is_empty()
    }

    pub(crate) fn require_known_schema(
        &self,
        app_id: &PackageId,
    ) -> Result<&ConfigSchema, RuntimeError> {
        self.schemas.get(app_id).ok_or_else(|| {
            invalid(format!(
                "profile app settings cannot be updated for unknown app `{app_id}`; no manifest config schema is registered"
            ))
        })
    }

    pub(crate) fn validate_known_block(
        &self,
        settings: &ProfileAppSettings,
    ) -> Result<(), RuntimeError> {
        if let Some(schema) = self.schemas.get(settings.app_id()) {
            validate_values(settings.app_id(), schema, settings.values())?;
        }
        Ok(())
    }

    pub(crate) fn validate_resolved_block(
        &self,
        app_id: &PackageId,
        values: &BTreeMap<SettingKey, HostValue>,
    ) -> Result<(), RuntimeError> {
        if let Some(schema) = self.schemas.get(app_id) {
            validate_values(app_id, schema, values)?;
            validate_required(app_id, schema, values)?;
        }
        Ok(())
    }
}

fn validate_values(
    app_id: &PackageId,
    schema: &ConfigSchema,
    values: &BTreeMap<SettingKey, HostValue>,
) -> Result<(), RuntimeError> {
    for (key, value) in values {
        let Some(declaration) = schema.get(key) else {
            return Err(invalid(format!(
                "app `{app_id}` config schema does not declare setting `{key}`"
            )));
        };
        if !kind_matches(declaration.kind(), value) {
            return Err(invalid(format!(
                "setting `{key}` for app `{app_id}` must be a `{}` value",
                declaration.kind()
            )));
        }
    }
    Ok(())
}

fn validate_required(
    app_id: &PackageId,
    schema: &ConfigSchema,
    values: &BTreeMap<SettingKey, HostValue>,
) -> Result<(), RuntimeError> {
    for declaration in schema.settings() {
        if declaration.is_required() && !values.contains_key(declaration.key()) {
            return Err(invalid(format!(
                "app `{app_id}` requires setting `{}` but the resolved profile does not provide it",
                declaration.key()
            )));
        }
    }
    Ok(())
}

fn kind_matches(kind: SettingKind, value: &HostValue) -> bool {
    match kind {
        SettingKind::Bool => matches!(value, HostValue::Bool(_)),
        SettingKind::Integer => matches!(value, HostValue::Integer(_)),
        SettingKind::Float => matches!(value, HostValue::Float(_)),
        SettingKind::String => matches!(value, HostValue::String(_)),
        SettingKind::Array => matches!(value, HostValue::Array(_)),
        SettingKind::Map => matches!(value, HostValue::Map(_)),
    }
}

fn invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ProfileInvalid, message)
}
