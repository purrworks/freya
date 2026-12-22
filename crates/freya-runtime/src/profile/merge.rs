//! Deterministic defaults layering and profile resolution.
//!
//! `profile/v1` defines one flat profile document: it has no profile
//! inheritance or named overlay chain. The merge rule is therefore deliberately
//! minimal and deterministic:
//!
//! - host [`ProfileDefaults`] are the built-in layer;
//! - one selected or active [`Profile`] is layered above them;
//! - when the profile sets a [`ModelSelection`] or default app package, that
//!   value wins over the defaults; an absent value inherits the defaults;
//! - app-scoped settings merge per app package and per setting key: defaults
//!   provide the base block and the selected profile overrides one key at a
//!   time, adding keys the defaults do not set and leaving default-only keys
//!   in place;
//! - merged blocks are sorted by app package id and key; every known manifest
//!   config schema validates keys, value kinds and required settings on the
//!   merged result, so an invalid or foreign override is rejected rather than
//!   ignored or widened.
//!
//! Resolution never creates aliases, inherits from another profile, copies
//! settings across apps or grants capabilities. Unknown apps without a known
//! schema remain bounded generic data. When no active profile is selected,
//! resolving the active selection returns defaults alone.

use std::collections::BTreeMap;

use freya_lua_host::HostValue;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::manifest::{PackageId, SettingKey};

use super::identity::{ModelSelection, ProfileId};
use super::schema::{Profile, ProfileAppSettings};
use super::settings::AppConfigSchemas;
use super::store::ProfileStore;

/// Built-in host defaults layered beneath every selected profile.
///
/// Defaults carry only generic host configuration: an optional provider/model
/// reference, an optional default app package and bounded app-scoped settings
/// blocks. They never carry capability grants, credentials, endpoint URLs or
/// app-specific meaning.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileDefaults {
    model: Option<ModelSelection>,
    default_app: Option<PackageId>,
    app_settings: Vec<ProfileAppSettings>,
}

impl ProfileDefaults {
    /// Creates empty host defaults with no model, default app or settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the default generic provider/model selection reference.
    pub fn with_model(mut self, model: ModelSelection) -> Self {
        self.model = Some(model);
        self
    }

    /// Sets the default app package to launch.
    pub fn with_default_app(mut self, app_id: PackageId) -> Self {
        self.default_app = Some(app_id);
        self
    }

    /// Adds one app-scoped default settings block, rejecting duplicate apps.
    ///
    /// Blocks stay sorted by package id for stable equality.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when defaults already
    /// store settings for the same app package.
    pub fn with_app_settings(mut self, settings: ProfileAppSettings) -> Result<Self, RuntimeError> {
        let index = match self
            .app_settings
            .binary_search_by(|existing| existing.app_id().cmp(settings.app_id()))
        {
            Ok(_) => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    "profile defaults must name each app package at most once",
                ));
            }
            Err(index) => index,
        };
        self.app_settings.insert(index, settings);
        Ok(self)
    }

    /// Returns the default provider/model selection reference, if configured.
    pub fn model(&self) -> Option<&ModelSelection> {
        self.model.as_ref()
    }

    /// Returns the default app package to launch, if configured.
    pub fn default_app(&self) -> Option<&PackageId> {
        self.default_app.as_ref()
    }

    /// Returns the default app settings blocks in ascending package id order.
    pub fn app_settings(&self) -> &[ProfileAppSettings] {
        &self.app_settings
    }

    /// Returns the default settings block for one app package, if present.
    pub fn app_settings_for(&self, app_id: &PackageId) -> Option<&ProfileAppSettings> {
        self.app_settings
            .binary_search_by(|settings| settings.app_id().cmp(app_id))
            .ok()
            .map(|index| &self.app_settings[index])
    }
}

/// Deterministic host configuration produced by resolving defaults and a
/// selected profile.
///
/// The resolved value carries the merged model selection, default app package
/// and bounded app-scoped settings blocks sorted by app package id. It is
/// owned data with no capability grant, credential, provider object or
/// presentation handle.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedProfile {
    profile_id: Option<ProfileId>,
    model: Option<ModelSelection>,
    default_app: Option<PackageId>,
    app_settings: Vec<ProfileAppSettings>,
}

impl ResolvedProfile {
    /// Returns the selected profile id, or `None` when defaults resolved alone.
    pub fn profile_id(&self) -> Option<&ProfileId> {
        self.profile_id.as_ref()
    }

    /// Returns the resolved provider/model selection reference, if any.
    pub fn model(&self) -> Option<&ModelSelection> {
        self.model.as_ref()
    }

    /// Returns the resolved default app package to launch, if any.
    pub fn default_app(&self) -> Option<&PackageId> {
        self.default_app.as_ref()
    }

    /// Returns resolved app settings blocks in ascending package id order.
    pub fn app_settings(&self) -> &[ProfileAppSettings] {
        &self.app_settings
    }

    /// Returns the resolved settings block for one app package, if present.
    pub fn app_settings_for(&self, app_id: &PackageId) -> Option<&ProfileAppSettings> {
        self.app_settings
            .binary_search_by(|settings| settings.app_id().cmp(app_id))
            .ok()
            .map(|index| &self.app_settings[index])
    }

    /// Returns one resolved app-scoped setting value, if present.
    pub fn setting(&self, app_id: &PackageId, key: &SettingKey) -> Option<&HostValue> {
        self.app_settings_for(app_id)
            .and_then(|block| block.value(key))
    }
}

impl ProfileStore {
    /// Resolves one stored profile layered over the host defaults.
    ///
    /// The named profile must be stored. The result applies the documented
    /// merge precedence: profile model, default app and app setting keys
    /// override defaults, while absent profile values inherit defaults. Both
    /// layers and the merged result are validated against known manifest config
    /// schemas, including required settings on the merged result.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileNotFound`] when `id` is not stored
    /// and [`RuntimeErrorCode::ProfileInvalid`] when a default or profile block
    /// is invalid against a known schema or a required resolved setting is
    /// missing.
    pub fn resolve_profile(
        &self,
        id: &ProfileId,
        defaults: &ProfileDefaults,
        schemas: &AppConfigSchemas,
    ) -> Result<ResolvedProfile, RuntimeError> {
        let profile = self.profile(id)?;
        resolve_layers(defaults, Some(profile), schemas)
    }

    /// Resolves the active profile layered over the host defaults.
    ///
    /// When no profile is selected, defaults resolve alone with no profile id.
    /// Selection and merge precedence match [`resolve_profile`](Self::resolve_profile).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileInvalid`] when the defaults, the
    /// active profile or the merged result fails a known manifest config schema
    /// validation.
    pub fn resolve_active(
        &self,
        defaults: &ProfileDefaults,
        schemas: &AppConfigSchemas,
    ) -> Result<ResolvedProfile, RuntimeError> {
        match self.active_profile() {
            Some(profile) => resolve_layers(defaults, Some(profile), schemas),
            None => resolve_layers(defaults, None, schemas),
        }
    }
}

fn resolve_layers(
    defaults: &ProfileDefaults,
    profile: Option<&Profile>,
    schemas: &AppConfigSchemas,
) -> Result<ResolvedProfile, RuntimeError> {
    for settings in defaults.app_settings() {
        schemas
            .validate_known_block(settings)
            .map_err(|error| with_context("profile defaults", error))?;
    }

    if let Some(profile) = profile {
        profile.validate()?;
        for settings in profile.app_settings() {
            schemas
                .validate_known_block(settings)
                .map_err(|error| with_context(&format!("profile `{}`", profile.id()), error))?;
        }
    }

    let model = match profile.and_then(Profile::model) {
        Some(model) => Some(model.clone()),
        None => defaults.model().cloned(),
    };
    if let Some(selection) = &model {
        selection.validate().map_err(|error| {
            invalid(format!(
                "resolved model selection is invalid: {}",
                error.message()
            ))
        })?;
    }

    let default_app = match profile.and_then(Profile::default_app) {
        Some(app_id) => Some(app_id.clone()),
        None => defaults.default_app().cloned(),
    };

    let mut merged: BTreeMap<PackageId, BTreeMap<SettingKey, HostValue>> = BTreeMap::new();
    for settings in defaults.app_settings() {
        let _previous = merged.insert(settings.app_id().clone(), settings.values().clone());
    }
    if let Some(profile) = profile {
        for settings in profile.app_settings() {
            let target = merged.entry(settings.app_id().clone()).or_default();
            for (key, value) in settings.values() {
                let _previous = target.insert(key.clone(), value.clone());
            }
        }
    }

    if let Some(app_id) = &default_app {
        if !merged.contains_key(app_id) {
            let empty = BTreeMap::new();
            schemas
                .validate_resolved_block(app_id, &empty)
                .map_err(|error| with_context("resolved profile", error))?;
        }
    }

    let mut app_settings = Vec::with_capacity(merged.len());
    for (app_id, values) in merged {
        schemas
            .validate_resolved_block(&app_id, &values)
            .map_err(|error| with_context("resolved profile", error))?;
        let block = ProfileAppSettings::new(app_id.clone(), values).map_err(|error| {
            invalid(format!(
                "resolved profile app `{app_id}` settings are invalid: {}",
                error.message()
            ))
        })?;
        app_settings.push(block);
    }

    Ok(ResolvedProfile {
        profile_id: profile.map(|profile| profile.id().clone()),
        model,
        default_app,
        app_settings,
    })
}

fn with_context(context: &str, error: RuntimeError) -> RuntimeError {
    RuntimeError::new(error.code(), format!("{context}: {}", error.message()))
}

fn invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ProfileInvalid, message)
}
