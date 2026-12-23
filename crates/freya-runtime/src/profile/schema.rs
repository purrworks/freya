//! Host profile and app-scoped settings DTOs.

use std::collections::BTreeMap;

use freya_lua_host::{HostValue, ValueLimits};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::manifest::{PackageId, SettingKey};

use super::identity::{ModelSelection, ProfileId, ProfileName};
use super::protocol::ProfileVersion;

/// Bounded app-scoped setting values stored in one host profile.
///
/// The block is keyed by the owning app package id and holds a sorted map of
/// bounded [`HostValue`] entries keyed by [`SettingKey`]. Keys must be unique
/// within one app block; duplicate keys are rejected fail-closed. Values are
/// generic app data whose shape and meaning belong to the owning Lua package
/// and its manifest config schema; the profile schema never interprets them,
/// never grants capabilities and imposes no application-specific fields.
///
/// Structural value bounds mirror the runtime value model: depth, entry count,
/// string and key byte length, whole-value count and total string bytes follow
/// [`ValueLimits::default`], and non-finite floats are rejected. The runtime
/// reapplies its configured value limits
/// whenever profile data later crosses the Lua boundary.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileAppSettings {
    app_id: PackageId,
    values: BTreeMap<SettingKey, HostValue>,
}

impl ProfileAppSettings {
    /// Creates bounded settings for one app package.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when two entries use the
    /// same key or when any value exceeds the default
    /// [`ValueLimits`](freya_lua_host::ValueLimits) or contains a non-finite
    /// float.
    pub fn new(
        app_id: PackageId,
        values: impl IntoIterator<Item = (SettingKey, HostValue)>,
    ) -> Result<Self, RuntimeError> {
        let limits = ValueLimits::default();
        let mut bounded = BTreeMap::new();
        for (key, value) in values {
            value.validate(&limits).map_err(|error| {
                RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    format!(
                        "profile app setting exceeded value limits: {}",
                        error.message()
                    ),
                )
            })?;
            validate_host_value("profile app setting", &value, &limits, 0)?;
            if bounded.insert(key, value).is_some() {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    "profile app setting keys must be unique within one app",
                ));
            }
        }
        Ok(Self {
            app_id,
            values: bounded,
        })
    }

    /// Returns the app package identity this settings block belongs to.
    pub fn app_id(&self) -> &PackageId {
        &self.app_id
    }

    /// Returns all setting values in stable key order.
    pub fn values(&self) -> &BTreeMap<SettingKey, HostValue> {
        &self.values
    }

    /// Returns the value stored for `key`, if present.
    pub fn value(&self, key: &SettingKey) -> Option<&HostValue> {
        self.values.get(key)
    }

    /// Returns whether this app settings block stores no values.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Owned host profile (`profile/v1`) configuration envelope.
///
/// A profile carries its schema version, bounded identity and display name,
/// optional generic provider/model selection reference, optional default app
/// package to launch and at most one app-scoped settings block per package.
/// It contains no parsed file handle, storage path, model provider SDK,
/// credential, capability grant or presentation object.
///
/// The host profile system owns loading, storage, merging and selection of
/// profiles; app setting content, schema and editing UI belong to the owning
/// Lua package. The generic host profile store, merge resolver and config
/// adapter boundary exist in this module, and the Rune desktop composition root
/// loads profiles, feeds discovered manifest config schemas into validation and
/// launches the resolved default app bundle; host profile config UI and
/// app-specific settings UI remain later milestones.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    version: ProfileVersion,
    id: ProfileId,
    name: ProfileName,
    model: Option<ModelSelection>,
    default_app: Option<PackageId>,
    app_settings: Vec<ProfileAppSettings>,
}

impl Profile {
    /// Creates a version 1 profile with no model, default app or app settings.
    pub fn new(id: ProfileId, name: ProfileName) -> Self {
        Self {
            version: ProfileVersion::CURRENT,
            id,
            name,
            model: None,
            default_app: None,
            app_settings: Vec::new(),
        }
    }

    /// Sets the generic provider/model selection reference.
    pub fn with_model(mut self, model: ModelSelection) -> Self {
        self.model = Some(model);
        self
    }

    /// Sets the default app package for this profile to launch.
    pub fn with_default_app(mut self, app_id: PackageId) -> Self {
        self.default_app = Some(app_id);
        self
    }

    /// Adds one app-scoped settings block, rejecting a duplicate app id.
    ///
    /// Blocks stay sorted by package id for stable equality.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when this profile already
    /// stores settings for the same app package.
    pub fn with_app_settings(mut self, settings: ProfileAppSettings) -> Result<Self, RuntimeError> {
        let index = match self
            .app_settings
            .binary_search_by(|existing| existing.app_id.cmp(&settings.app_id))
        {
            Ok(_) => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    "profile app settings must name each app package at most once",
                ));
            }
            Err(index) => index,
        };
        self.app_settings.insert(index, settings);
        Ok(self)
    }

    /// Returns the profile schema version carried by this profile.
    pub const fn version(&self) -> ProfileVersion {
        self.version
    }

    /// Returns the profile identity.
    pub fn id(&self) -> &ProfileId {
        &self.id
    }

    /// Returns the bounded profile display name.
    pub fn name(&self) -> &ProfileName {
        &self.name
    }

    /// Returns the optional generic provider/model selection reference.
    pub fn model(&self) -> Option<&ModelSelection> {
        self.model.as_ref()
    }

    /// Returns the optional default app package to launch.
    pub fn default_app(&self) -> Option<&PackageId> {
        self.default_app.as_ref()
    }

    /// Returns app-scoped settings blocks in stable package id order.
    pub fn app_settings(&self) -> &[ProfileAppSettings] {
        &self.app_settings
    }

    /// Returns the settings block for one app package, if present.
    pub fn app_settings_for(&self, app_id: &PackageId) -> Option<&ProfileAppSettings> {
        self.app_settings
            .binary_search_by(|settings| settings.app_id.cmp(app_id))
            .ok()
            .map(|index| &self.app_settings[index])
    }

    /// Revalidates this profile against the closed `profile/v1` invariants.
    ///
    /// The check confirms the current schema version, the provider/model
    /// selection bounds and unique app settings blocks. It never validates
    /// setting values against an app manifest schema and never grants a
    /// capability: use [`AppConfigSchemas`](super::AppConfigSchemas) where a
    /// manifest config schema is known and the profile store for app-scoped
    /// setting validation.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileUnsupported`] for an unsupported
    /// schema version and [`RuntimeErrorCode::ProfileInvalid`] for an invalid
    /// model selection or duplicate app settings block.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.version != ProfileVersion::CURRENT {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ProfileUnsupported,
                format!(
                    "unsupported profile schema version `{}`; expected `{}`",
                    self.version,
                    ProfileVersion::CURRENT
                ),
            ));
        }
        if let Some(model) = &self.model {
            model.validate().map_err(|error| {
                RuntimeError::new(
                    RuntimeErrorCode::ProfileInvalid,
                    format!(
                        "profile `{}` model selection is invalid: {}",
                        self.id,
                        error.message()
                    ),
                )
            })?;
        }
        for pair in self.app_settings.windows(2) {
            if pair[0].app_id == pair[1].app_id {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::ProfileInvalid,
                    format!(
                        "profile `{}` stores settings for app `{}` more than once",
                        self.id, pair[0].app_id
                    ),
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn replace_app_settings(&mut self, settings: ProfileAppSettings) {
        match self
            .app_settings
            .binary_search_by(|existing| existing.app_id.cmp(settings.app_id()))
        {
            Ok(index) => self.app_settings[index] = settings,
            Err(index) => self.app_settings.insert(index, settings),
        }
    }
}

fn validate_host_value(
    kind: &str,
    value: &HostValue,
    limits: &ValueLimits,
    depth: usize,
) -> Result<(), RuntimeError> {
    match value {
        HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => Ok(()),
        HostValue::Float(value) => {
            if value.is_finite() {
                Ok(())
            } else {
                Err(RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    format!("{kind} float must be finite"),
                ))
            }
        }
        HostValue::String(value) => check_string(kind, value, limits),
        HostValue::Array(values) => {
            if depth >= limits.max_depth {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    format!("{kind} nesting exceeded {} levels", limits.max_depth),
                ));
            }
            if values.len() > limits.max_items {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    format!("{kind} array exceeded {} entries", limits.max_items),
                ));
            }
            for value in values {
                validate_host_value(kind, value, limits, depth + 1)?;
            }
            Ok(())
        }
        HostValue::Map(values) => {
            if depth >= limits.max_depth {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    format!("{kind} nesting exceeded {} levels", limits.max_depth),
                ));
            }
            if values.len() > limits.max_items {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    format!("{kind} map exceeded {} entries", limits.max_items),
                ));
            }
            for (key, value) in values {
                check_string(kind, key, limits)?;
                validate_host_value(kind, value, limits, depth + 1)?;
            }
            Ok(())
        }
    }
}

fn check_string(kind: &str, value: &str, limits: &ValueLimits) -> Result<(), RuntimeError> {
    if value.len() > limits.max_string_bytes {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} string exceeded {} bytes", limits.max_string_bytes),
        ));
    }
    Ok(())
}
