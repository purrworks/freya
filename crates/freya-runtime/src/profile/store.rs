//! Deterministic host profile collection and app-scoped settings store.
//!
//! [`ProfileStore`] owns validated `profile/v1` [`Profile`] values keyed by
//! [`ProfileId`] together with an optional active profile selection. Profiles
//! are stored and listed in ascending profile id order, duplicate ids and
//! duplicate app settings blocks are rejected fail-closed, and an active
//! selection is cleared when its profile is removed.
//!
//! The store holds profile values as app data only. It never records a
//! capability declaration or grant, never talks to the Host Capability Broker
//! and never executes Lua or provider code. App-scoped settings are bounded by
//! the default [`ValueLimits`](freya_lua_host::ValueLimits) through
//! [`ProfileAppSettings`] and are checked against known manifest
//! [`AppConfigSchemas`] where a schema is registered. Explicit app-settings
//! updates require a known app schema and reject unknown apps, undeclared keys
//! and wrong value kinds; profiles loaded generically keep bounded blocks for
//! apps whose schema is not known yet and are validated again when schemas are
//! supplied.

use std::collections::BTreeMap;

use freya_lua_host::HostValue;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::manifest::{PackageId, SettingKey};

use super::identity::ProfileId;
use super::schema::{Profile, ProfileAppSettings};
use super::settings::AppConfigSchemas;

/// Deterministic collection of validated host profiles and the active choice.
///
/// A store starts empty with no active profile. Creating, updating, selecting
/// and resolving profiles operate by [`ProfileId`]; listing returns profiles in
/// ascending profile id order. Removing the active profile clears the active
/// selection instead of leaving a dangling reference. Defaults resolution
/// ([`resolve_active`](Self::resolve_active)) merges host defaults with the
/// active profile or resolves defaults alone when no profile is active.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileStore {
    profiles: BTreeMap<ProfileId, Profile>,
    active: Option<ProfileId>,
}

impl ProfileStore {
    /// Creates an empty profile store with no active profile.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the active profile id, if one is selected.
    pub fn active_profile_id(&self) -> Option<&ProfileId> {
        self.active.as_ref()
    }

    /// Returns the active profile, if one is selected.
    pub fn active_profile(&self) -> Option<&Profile> {
        self.active.as_ref().and_then(|id| self.profiles.get(id))
    }

    /// Selects an existing profile as the active profile.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileNotFound`] when `id` is not stored.
    pub fn select_profile(&mut self, id: &ProfileId) -> Result<(), RuntimeError> {
        if !self.profiles.contains_key(id) {
            return Err(not_found(id));
        }
        self.active = Some(id.clone());
        Ok(())
    }

    /// Clears the active profile selection.
    pub fn clear_active_profile(&mut self) {
        self.active = None;
    }

    /// Returns the stored profile with the given identity.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileNotFound`] when `id` is not stored.
    pub fn profile(&self, id: &ProfileId) -> Result<&Profile, RuntimeError> {
        self.profiles.get(id).ok_or_else(|| not_found(id))
    }

    /// Returns every stored profile in ascending profile id order.
    pub fn list_profiles(&self) -> Vec<&Profile> {
        self.profiles.values().collect()
    }

    /// Validates and stores a new profile.
    ///
    /// The profile schema invariants are checked, app settings blocks are
    /// validated against known manifest config schemas where registered, and
    /// the profile id must not already exist. Creating a profile does not
    /// change the active selection.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileInvalid`] when the profile is
    /// invalid, an app settings block violates a known schema or the profile
    /// id already exists, and [`RuntimeErrorCode::ProfileUnsupported`] for an
    /// unsupported schema version.
    pub fn create_profile(
        &mut self,
        profile: Profile,
        schemas: &AppConfigSchemas,
    ) -> Result<(), RuntimeError> {
        validate_profile(&profile, schemas)?;
        if self.profiles.contains_key(profile.id()) {
            return Err(invalid(format!(
                "profile id `{}` is already registered in the profile store",
                profile.id()
            )));
        }
        let _previous = self.profiles.insert(profile.id().clone(), profile);
        Ok(())
    }

    /// Validates and replaces an existing profile with the same identity.
    ///
    /// The profile id must already exist. Replacing a profile keeps the active
    /// selection pointing at the updated profile.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileNotFound`] when the profile id is not
    /// stored, [`RuntimeErrorCode::ProfileInvalid`] when the profile or a known
    /// app settings schema check fails, and
    /// [`RuntimeErrorCode::ProfileUnsupported`] for an unsupported schema
    /// version.
    pub fn update_profile(
        &mut self,
        profile: Profile,
        schemas: &AppConfigSchemas,
    ) -> Result<(), RuntimeError> {
        if !self.profiles.contains_key(profile.id()) {
            return Err(not_found(profile.id()));
        }
        validate_profile(&profile, schemas)?;
        let _previous = self.profiles.insert(profile.id().clone(), profile);
        Ok(())
    }

    /// Removes and returns the profile with the given identity.
    ///
    /// Removing the active profile clears the active selection so no dangling
    /// profile id remains.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileNotFound`] when `id` is not stored.
    pub fn remove_profile(&mut self, id: &ProfileId) -> Result<Profile, RuntimeError> {
        let removed = self.profiles.remove(id).ok_or_else(|| not_found(id))?;
        if self.active.as_ref() == Some(id) {
            self.active = None;
        }
        Ok(removed)
    }

    /// Revalidates every stored profile against the known app config schemas.
    ///
    /// This is the check to run after loading a profile document whose app
    /// schemas may have become known. It checks declared keys and value kinds
    /// for known apps and leaves blocks for apps without a known schema as
    /// bounded generic data.
    ///
    /// # Errors
    ///
    /// Returns the first [`RuntimeErrorCode::ProfileInvalid`] or
    /// [`RuntimeErrorCode::ProfileUnsupported`] validation failure in
    /// deterministic profile id order.
    pub fn validate(&self, schemas: &AppConfigSchemas) -> Result<(), RuntimeError> {
        for profile in self.profiles.values() {
            validate_profile(profile, schemas)?;
        }
        if let Some(active) = &self.active {
            if !self.profiles.contains_key(active) {
                return Err(invalid(format!(
                    "active profile id `{active}` is not registered in the profile store"
                )));
            }
        }
        Ok(())
    }

    /// Returns one app-scoped settings block for a stored profile.
    ///
    /// Returns `Ok(None)` when the profile exists but stores no block for that
    /// app package. Retrieval is generic data access and does not require a
    /// known app schema.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileNotFound`] when `profile_id` is not
    /// stored.
    pub fn app_settings(
        &self,
        profile_id: &ProfileId,
        app_id: &PackageId,
    ) -> Result<Option<&ProfileAppSettings>, RuntimeError> {
        let profile = self.profile(profile_id)?;
        Ok(profile.app_settings_for(app_id))
    }

    /// Validates and replaces one app-scoped settings block in a profile.
    ///
    /// The app package must have a known manifest config schema; every stored
    /// key must be declared by that schema and every value must match the
    /// declared value kind. The whole block is validated before the stored
    /// profile changes, so a rejected update leaves the previous block intact.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileNotFound`] when `profile_id` is not
    /// stored and [`RuntimeErrorCode::ProfileInvalid`] when the app schema is
    /// unknown or the block contains a foreign key or wrong value kind.
    pub fn update_app_settings(
        &mut self,
        profile_id: &ProfileId,
        settings: ProfileAppSettings,
        schemas: &AppConfigSchemas,
    ) -> Result<(), RuntimeError> {
        if !self.profiles.contains_key(profile_id) {
            return Err(not_found(profile_id));
        }
        let _schema = schemas.require_known_schema(settings.app_id())?;
        let profile = self
            .profiles
            .get_mut(profile_id)
            .ok_or_else(|| not_found(profile_id))?;
        schemas.validate_known_block(&settings)?;
        profile.replace_app_settings(settings);
        Ok(())
    }

    /// Validates and updates one app-scoped setting in a profile.
    ///
    /// The app package must have a known manifest config schema and the key
    /// must be declared with a matching value kind. The value is bounded by the
    /// default [`ValueLimits`](freya_lua_host::ValueLimits). Validation happens
    /// before the stored profile changes. Required settings are enforced when
    /// defaults and the selected profile are resolved, because a required value
    /// may come from either layer.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileNotFound`] when `profile_id` is not
    /// stored and [`RuntimeErrorCode::ProfileInvalid`] when the app schema is
    /// unknown, the key is foreign to the schema, the value kind mismatches or
    /// the value exceeds the runtime value limits.
    pub fn set_app_setting(
        &mut self,
        profile_id: &ProfileId,
        app_id: &PackageId,
        key: SettingKey,
        value: HostValue,
        schemas: &AppConfigSchemas,
    ) -> Result<(), RuntimeError> {
        if !self.profiles.contains_key(profile_id) {
            return Err(not_found(profile_id));
        }
        let _schema = schemas.require_known_schema(app_id)?;
        let profile = self
            .profiles
            .get_mut(profile_id)
            .ok_or_else(|| not_found(profile_id))?;
        let mut values = match profile.app_settings_for(app_id) {
            Some(block) => block.values().clone(),
            None => BTreeMap::new(),
        };
        let _previous = values.insert(key, value);
        let settings = ProfileAppSettings::new(app_id.clone(), values).map_err(|error| {
            RuntimeError::new(
                RuntimeErrorCode::ProfileInvalid,
                format!(
                    "profile `{profile_id}` app `{app_id}` setting is invalid: {}",
                    error.message()
                ),
            )
        })?;
        schemas.validate_known_block(&settings)?;
        profile.replace_app_settings(settings);
        Ok(())
    }

    pub(crate) fn insert_decoded(&mut self, profile: Profile) -> Result<(), RuntimeError> {
        if self.profiles.contains_key(profile.id()) {
            return Err(invalid(format!(
                "profile id `{}` is duplicated in the encoded profile document",
                profile.id()
            )));
        }
        let _previous = self.profiles.insert(profile.id().clone(), profile);
        Ok(())
    }

    pub(crate) fn set_decoded_active(&mut self, id: ProfileId) -> Result<(), RuntimeError> {
        if !self.profiles.contains_key(&id) {
            return Err(invalid(format!(
                "active profile id `{id}` is not defined in the encoded profile document"
            )));
        }
        self.active = Some(id);
        Ok(())
    }
}

fn validate_profile(profile: &Profile, schemas: &AppConfigSchemas) -> Result<(), RuntimeError> {
    profile.validate()?;
    for settings in profile.app_settings() {
        schemas.validate_known_block(settings).map_err(|error| {
            RuntimeError::new(
                error.code(),
                format!("profile `{}`: {}", profile.id(), error.message()),
            )
        })?;
    }
    Ok(())
}

fn not_found(id: &ProfileId) -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorCode::ProfileNotFound,
        format!("profile `{id}` is not registered in the profile store"),
    )
}

fn invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ProfileInvalid, message)
}
