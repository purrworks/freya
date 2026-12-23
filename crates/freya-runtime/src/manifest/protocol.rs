//! Manifest schema, host API, engine and package kind markers.

use std::fmt;

/// Version of the package manifest schema carried by every
/// [`PackageManifest`](crate::manifest::PackageManifest).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ManifestVersion {
    /// Version 1, spelled `manifest/v1` in manifests and diagnostics.
    V1,
}

impl ManifestVersion {
    /// The manifest schema version this runtime currently defines.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable version spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "manifest/v1",
        }
    }
}

impl fmt::Display for ManifestVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Host API version a package manifest requires.
///
/// `manifest/v1` defines only host API version 1, spelled `api_version = 1` in
/// a manifest and `1` in diagnostics. A conforming parser rejects any other
/// host API version before package code runs; the runtime never guesses
/// compatibility across API versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HostApiVersion {
    /// Host API version 1, spelled `1` in manifests and diagnostics.
    V1,
}

impl HostApiVersion {
    /// The host API version this runtime currently accepts.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable version spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "1",
        }
    }
}

impl fmt::Display for HostApiVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Lua engine a package entry runs on.
///
/// `manifest/v1` accepts only Lua 5.4, spelled `lua5.4`. An unknown or
/// unsupported engine spelling is rejected fail-closed by the manifest parser
/// instead of falling back to another interpreter or trust mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PackageEngine {
    /// Lua 5.4, spelled `lua5.4` in manifests and diagnostics.
    Lua54,
}

impl PackageEngine {
    /// The engine this runtime currently accepts.
    pub const CURRENT: Self = Self::Lua54;

    /// Returns the stable engine spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lua54 => "lua5.4",
        }
    }
}

impl fmt::Display for PackageEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Closed package role vocabulary for `manifest/v1`.
///
/// A package is one of three roles: a launchable `app` that owns application
/// commands and instances, a non-launchable `plugin` that contributes
/// services, tools, events or UI views, or a non-launchable `skill` that
/// contributes skill definitions. A bundle is a distribution grouping rather
/// than a package role and is therefore not a manifest kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PackageKind {
    /// A launchable application package that owns instances and UI.
    App,
    /// A non-launchable package contributing services, tools, events or UI.
    Plugin,
    /// A non-launchable package contributing skill definitions.
    Skill,
}

impl PackageKind {
    /// Returns the stable lowercase kind spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Plugin => "plugin",
            Self::Skill => "skill",
        }
    }

    /// Returns whether this package role may be launched as an app instance.
    ///
    /// Only [`PackageKind::App`] is launchable. Plugins and skills are mounted
    /// by an owning app or host and never own app instances themselves.
    pub const fn is_launchable(self) -> bool {
        matches!(self, Self::App)
    }
}

impl fmt::Display for PackageKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
