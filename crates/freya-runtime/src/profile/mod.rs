//! Versioned host profile schema and generic configuration engine
//! (`profile/v1`).
//!
//! This module owns the versioned `profile/v1` host profile schema and the
//! generic host profile configuration engine. It contains no app-specific
//! setting semantics, no config UI, no model provider catalog wiring and no
//! presentation object. Every type is plain owned data with no vendor SDK
//! type and no Rune, DOM, GPU, window or Lua state type.
//!
//! A [`Profile`] carries:
//!
//! - the `profile/v1` schema marker ([`ProfileVersion`]);
//! - a bounded [`ProfileId`] and display [`ProfileName`];
//! - an optional [`ModelSelection`] that references a host [`ProviderId`] and
//!   an opaque vendor [`ModelId`] string without embedding any vendor SDK;
//! - an optional default [`PackageId`](crate::manifest::PackageId) to launch;
//! - zero or more app-scoped [`ProfileAppSettings`] blocks keyed by package id,
//!   each holding bounded [`HostValue`](freya_lua_host::HostValue) values keyed
//!   by [`SettingKey`](crate::manifest::SettingKey).
//!
//! # Host profile store and configuration engine
//!
//! [`ProfileStore`] owns validated profiles keyed by [`ProfileId`] and an
//! optional active selection. It supports deterministic create, update, remove,
//! list and selection operations and retrieves or updates app-scoped settings.
//! App setting values are bounded by the default
//! [`ValueLimits`](freya_lua_host::ValueLimits) through [`ProfileAppSettings`]
//! and are validated against known manifest config schemas collected in
//! [`AppConfigSchemas`] where a schema is known. Explicit app-settings updates
//! reject unknown apps, foreign setting keys and wrong value kinds fail-closed.
//!
//! [`ProfileDefaults`] defines the built-in host default layer. Resolving a
//! profile (or the active profile, or defaults alone when none is active)
//! yields an owned [`ResolvedProfile`] using documented deterministic
//! precedence: profile model, default app and app setting keys override
//! defaults, absent values inherit defaults, and app settings merge per app and
//! key with required settings validated against known schemas. Resolution never
//! widens unknown settings, copies settings across apps or grants capabilities.
//!
//! Serialization and persistence live at the explicit config adapter boundary:
//! [`ProfileCodec`] / [`ProfileJsonCodec`] encode and decode the closed
//! `profile/v1` JSON document fail-closed, [`ProfileStorage`] /
//! [`ProfileFileStorage`] provide bounded reads and atomic temporary-file plus
//! rename writes, and [`ProfileConfigAdapter`] / [`ProfileFileAdapter`] compose
//! the two seams. The format round-trips profile identities, names, model
//! selections, default app, app-scoped bounded host values and the active
//! profile selection while rejecting unknown fields, malformed values,
//! unsupported versions and duplicate ids. It carries no credential fields.
//!
//! # Host schema versus app settings
//!
//! The profile envelope is host-owned generic configuration: profile identity,
//! model selection references, default launch choice, storage, loading,
//! merging and host config UI belong to the host profile system. The meaning,
//! validation schema and editing UI of an app's settings block belong to the
//! owning Lua package: the manifest `manifest/v1` [`ConfigSchema`](crate::manifest::ConfigSchema) declares the
//! bounded setting keys and value kinds, and the app owns any settings view.
//! Profile values are app data, never capability grants; manifest capability
//! requests still require host approval through the Host Capability Broker.
//!
//! # Closed schema and compatibility
//!
//! `profile/v1` is a closed schema. Codecs, the store and the resolver reject
//! unknown schema versions, unknown fields, unknown enum spellings and
//! malformed identifiers fail-closed. The runtime accepts only
//! [`ProfileVersion::CURRENT`] (`profile/v1`); a future schema version requires
//! a new documented contract rather than a best-effort parse. The schema stays
//! a generic platform contract with no chat, persona, conversation, agent-loop
//! or subagent fields.
//!
//! Host configuration UI, app-specific settings UI and network vendor drivers
//! remain later milestones. The desktop
//! composition root loads profiles through this store, feeds discovered
//! manifest config schemas into [`AppConfigSchemas`] and launches the resolved
//! default app bundle.

mod codec;
mod identity;
mod merge;
mod protocol;
mod schema;
mod settings;
mod storage;
mod store;

#[cfg(test)]
mod tests;

pub use codec::{ProfileCodec, ProfileJsonCodec};
pub use identity::{ModelId, ModelSelection, ProfileId, ProfileName, ProviderId};
pub use merge::{ProfileDefaults, ResolvedProfile};
pub use protocol::ProfileVersion;
pub use schema::{Profile, ProfileAppSettings};
pub use settings::AppConfigSchemas;
pub use storage::{ProfileConfigAdapter, ProfileFileAdapter, ProfileFileStorage, ProfileStorage};
pub use store::ProfileStore;
