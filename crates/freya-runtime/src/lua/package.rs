//! Runtime-owned Lua package identity, manifest binding and service declarations.

use std::fs;
use std::path::Path;

use freya_kernel::{KernelName, PluginVersion};
use freya_lua_host::LuaHostError;
use freya_lua_host::LuaHostErrorCode;
use freya_lua_host::{PackageSource, RealmTrustMode};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::manifest::{PackageKind, PackageManifest, ResolvedEntryPath};

/// One Lua package the runtime can mount as a kernel plugin.
///
/// A package created from a manifest through [`LuaPackage::from_manifest`]
/// binds the validated `manifest/v1` data to runtime mounting: identity,
/// version, a confined file entry source whose package-local `require` root is
/// the canonical package root, provided/required/optional service names and the
/// original manifest for metadata, UI declaration and config schema access.
/// The manifest never selects a trust mode: a manifest-bound package stays
/// [`RealmTrustMode::AppManaged`], and capability declarations remain requests
/// with no authority. Kind rules remain explicit: only an `app` package is
/// launchable, while plugin and skill packages carry metadata only and cannot
/// be launched as an app.
#[derive(Clone, Debug)]
pub struct LuaPackage {
    id: KernelName,
    version: PluginVersion,
    source: PackageSource,
    provides: Vec<KernelName>,
    requires: Vec<KernelName>,
    optional_requires: Vec<KernelName>,
    trust_mode: RealmTrustMode,
    manifest: Option<Box<PackageManifest>>,
}

impl LuaPackage {
    /// Creates a package with an empty inline entry.
    ///
    /// A package without an entry cannot load; set one with
    /// [`LuaPackage::with_source`].
    pub fn new(id: impl Into<KernelName>, version: impl Into<PluginVersion>) -> Self {
        let id = id.into();
        let chunk_name = format!("@{}", id.as_str());
        Self {
            id,
            version: version.into(),
            source: PackageSource::inline("", chunk_name),
            provides: Vec::new(),
            requires: Vec::new(),
            optional_requires: Vec::new(),
            trust_mode: RealmTrustMode::AppManaged,
            manifest: None,
        }
    }

    /// Binds a validated `manifest/v1` manifest and its package root to a
    /// runtime Lua package.
    ///
    /// The manifest is revalidated, its entry path is confined with
    /// [`PackageManifest::resolve_entry`], the entry must name a `.lua` regular
    /// file under the canonical package root, and the resulting
    /// [`PackageSource::File`] entry uses the canonical package root as its
    /// package-local `require` module root. Provided, required and optional
    /// injected service names become kernel names. The manifest never selects a
    /// trust mode (the package stays [`RealmTrustMode::AppManaged`]) and
    /// capability declarations remain requests only.
    ///
    /// Binding reads filesystem metadata and resolves paths; it executes no
    /// Lua or package code.
    ///
    /// # Errors
    ///
    /// Returns the manifest validation, unsupported version or path-escape
    /// failure from [`PackageManifest::validate`] and
    /// [`PackageManifest::resolve_entry`], and
    /// [`RuntimeErrorCode::PackageLayoutInvalid`] when the entry does not name
    /// a `.lua` source file.
    pub fn from_manifest(
        manifest: PackageManifest,
        package_root: &Path,
    ) -> Result<Self, RuntimeError> {
        manifest.validate()?;
        let canonical_root = fs::canonicalize(package_root).map_err(|error| {
            RuntimeError::new(
                RuntimeErrorCode::ManifestInvalid,
                format!(
                    "package root `{}` is unavailable: {error}",
                    package_root.display()
                ),
            )
        })?;
        let entry = manifest.resolve_entry(&canonical_root)?;
        if entry.as_path().extension().and_then(|value| value.to_str()) != Some("lua") {
            return Err(RuntimeError::new(
                RuntimeErrorCode::PackageLayoutInvalid,
                format!(
                    "package `{}` entry `{}` must name a `.lua` source file",
                    manifest.id(),
                    manifest.entry().as_str()
                ),
            ));
        }
        Self::from_resolved_manifest(manifest, &canonical_root, &entry)
    }

    pub(crate) fn from_resolved_manifest(
        manifest: PackageManifest,
        canonical_root: &Path,
        entry: &ResolvedEntryPath,
    ) -> Result<Self, RuntimeError> {
        let source = PackageSource::file(entry.as_path()).with_module_root(canonical_root);
        let provides = manifest
            .provides()
            .iter()
            .map(|name| KernelName::from(name.as_str()))
            .collect();
        let requires = manifest
            .requires()
            .iter()
            .map(|name| KernelName::from(name.as_str()))
            .collect();
        let optional_requires = manifest
            .optional_requires()
            .iter()
            .map(|name| KernelName::from(name.as_str()))
            .collect();
        let package = Self {
            id: KernelName::from(manifest.id().as_str()),
            version: PluginVersion::from_string(manifest.package_version().as_str().to_owned()),
            source,
            provides,
            requires,
            optional_requires,
            trust_mode: RealmTrustMode::AppManaged,
            manifest: Some(Box::new(manifest)),
        };
        package.validate().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        Ok(package)
    }

    /// Sets the entry source.
    pub fn with_source(mut self, source: PackageSource) -> Self {
        self.source = source;
        self
    }

    /// Explicitly designates the Lua realm trust mode for this package.
    ///
    /// This is a Rust-only host composition decision: no manifest field, Lua
    /// package or callback can request or change it.
    /// [`RuntimeHandle::start_app`](crate::RuntimeHandle::start_app) mounts only
    /// App Managed packages and rejects an assembly carrying any other mode;
    /// a Host Trusted package is mounted explicitly as a host plugin through
    /// [`LuaPluginFactory`](crate::LuaPluginFactory).
    pub fn with_trust_mode(mut self, trust_mode: RealmTrustMode) -> Self {
        self.trust_mode = trust_mode;
        self
    }

    /// Declares one service this package provides.
    pub fn provide(mut self, name: impl Into<KernelName>) -> Self {
        self.provides.push(name.into());
        self
    }

    /// Declares one service this package requires before activation.
    pub fn require(mut self, name: impl Into<KernelName>) -> Self {
        self.requires.push(name.into());
        self
    }

    /// Declares one service that is injected only when a provider is present.
    ///
    /// An optional requirement never blocks activation and never pulls a
    /// provider into an app bundle.
    pub fn optional_require(mut self, name: impl Into<KernelName>) -> Self {
        self.optional_requires.push(name.into());
        self
    }

    /// Returns the package identity.
    pub fn id(&self) -> &KernelName {
        &self.id
    }

    /// Returns the package version.
    pub fn version(&self) -> &PluginVersion {
        &self.version
    }

    /// Returns the entry source.
    pub fn source(&self) -> &PackageSource {
        &self.source
    }

    /// Returns the service names this package provides.
    pub fn provides(&self) -> &[KernelName] {
        &self.provides
    }

    /// Returns the service names this package requires.
    pub fn requires(&self) -> &[KernelName] {
        &self.requires
    }

    /// Returns the service names this package optionally requires.
    pub fn optional_requires(&self) -> &[KernelName] {
        &self.optional_requires
    }

    /// Returns the Lua realm trust mode designated for this package.
    ///
    /// The default is [`RealmTrustMode::AppManaged`].
    pub fn trust_mode(&self) -> RealmTrustMode {
        self.trust_mode
    }

    /// Returns the bound `manifest/v1` manifest, if this package was created
    /// from a manifest.
    pub fn manifest(&self) -> Option<&PackageManifest> {
        self.manifest.as_deref()
    }

    /// Returns the bound manifest package kind, if this package was created
    /// from a manifest.
    pub fn kind(&self) -> Option<PackageKind> {
        self.manifest.as_deref().map(PackageManifest::kind)
    }

    /// Rejects a package that cannot be mounted.
    pub fn validate(&self) -> Result<(), LuaHostError> {
        if self.id.as_str().is_empty() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::PackageInvalid,
                "a Lua package id must not be empty",
            ));
        }
        self.trust_mode.ensure_enforceable()
    }
}
