//! Versioned package manifest schema, strict parser and entry path confinement
//! (`manifest/v1`).
//!
//! This module defines the owned, UI-independent data schema a package
//! manifest describes and implements strict parsing, validation and package
//! root entry path confinement. It contains no package discovery, module
//! loading or runtime storage: repository package discovery, manifest binding
//! and bundle assembly live in [`crate::package`], and Lua module loading lives
//! in `freya-lua-host`. Every type here is plain owned data with no
//! serialization dependency and no Rune, DOM, GPU, window or Lua state type.
//!
//! A [`PackageManifest`] starts from package identity and a bounded entry path
//! and may declare:
//!
//! - the `manifest/v1` schema marker ([`ManifestVersion`]), the supported host
//!   API version ([`HostApiVersion`]) and the `lua5.4` engine
//!   ([`PackageEngine`]);
//! - the closed package role ([`PackageKind`]: `app`, `plugin` or `skill`),
//!   where only an `app` is launchable and owns app instances;
//! - an optional [`PackageUiDeclaration`] naming the `ui/v1` protocol and the
//!   closed declared frontend slots;
//! - provided, required and optional service names ([`ServiceName`]);
//! - requested capabilities using [`CapabilityDeclaration`](crate::CapabilityDeclaration), which are
//!   requests only and never grants;
//! - the instance and background-execution policy ([`ExecutionPolicy`]);
//! - bounded package metadata ([`PackageMetadata`]);
//! - bounded public command, event and service declaration metadata
//!   ([`PackageDeclarations`]);
//! - a bounded app configuration schema ([`ConfigSchema`]) naming expected
//!   setting keys and value kinds.
//!
//! # Closed schema, parsing and compatibility
//!
//! `manifest/v1` is a closed schema parsed from the documented `app.toml`
//! subset by [`PackageManifest::parse_str`] and [`PackageManifest::parse_file`].
//! The parser rejects unknown schema versions, unknown tables or fields,
//! duplicate keys, table headers and inline keys, unknown enum spellings,
//! wrong value types, unsupported host API, engine or UI protocol versions,
//! unknown UI slots, conflicting service declarations and malformed paths
//! fail-closed before any package code runs. The runtime accepts only
//! [`ManifestVersion::CURRENT`] (`manifest/v1`), [`HostApiVersion::CURRENT`]
//! (`1`) and [`PackageEngine::CURRENT`] (`lua5.4`); a future schema, API or
//! engine version requires a new documented contract rather than a
//! best-effort parse. [`PackageManifest::validate`] rechecks the same manifest
//! invariants for manifests constructed through the Rust builders.
//!
//! The schema stays a generic platform contract. It contains no chat, persona,
//! agent-loop, conversation or subagent fields; those belong to app or plugin
//! packages and their own bounded data. [`EntryPath`] verifies bounded string
//! shape while [`EntryPath::validate_relative`] enforces the closed relative
//! POSIX path grammar and [`EntryPath::resolve_under`] (also reachable through
//! [`PackageManifest::resolve_entry`]) canonicalizes the package root and
//! entry, rejects missing roots and entries, and returns a [`ResolvedEntryPath`]
//! confined to the package root before package code runs. Repository package
//! discovery, layout validation, manifest binding, bundle assembly and the
//! host-owned local package store and LuaRocks runner adapter are implemented
//! in [`crate::package`]; module metadata manifests remain later milestones
//! while runtime package hot reload is implemented on
//! [`RuntimeHandle`](crate::RuntimeHandle) with fail-closed manifest and
//! package-root revalidation. Capability requests never grant authority; only a matching host
//! approval through the Host Capability Broker creates an effective grant.

mod declaration;
mod identity;
mod package;
mod parse;
mod path;
mod protocol;
mod syntax;

#[cfg(test)]
mod tests;

pub(crate) use identity::{validate_display_text, validate_identifier, validate_token};

pub use declaration::{
    ConfigSchema, DeclaredSymbol, ExecutionPolicy, InstancePolicy, PackageDeclarations,
    PackageMetadata, PackageUiDeclaration, SettingDeclaration, SettingKind,
};
pub use identity::{EntryPath, PackageId, PackageVersion, ServiceName, SettingKey};
pub use package::PackageManifest;
pub use path::ResolvedEntryPath;
pub use protocol::{HostApiVersion, ManifestVersion, PackageEngine, PackageKind};
