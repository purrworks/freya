//! The aggregate `manifest/v1` package manifest DTO.

use crate::capability::CapabilityDeclaration;

use super::declaration::{
    ConfigSchema, ExecutionPolicy, PackageDeclarations, PackageMetadata, PackageUiDeclaration,
};
use super::identity::{EntryPath, PackageId, PackageVersion, ServiceName};
use super::protocol::{HostApiVersion, ManifestVersion, PackageEngine, PackageKind};

/// Owned description of one package manifest (`manifest/v1`).
///
/// A manifest carries its schema version, package identity, role and version,
/// supported host API and `lua5.4` engine, bounded entry path, optional `ui/v1`
/// declaration, provided/required/optional service names, requested
/// capabilities, execution policy, bounded metadata, public interface metadata
/// and declared app config schema. It contains no parsed file handle, resolved
/// filesystem path, Lua state, provider SDK or runtime authority.
///
/// Capability requests are declarations only: recording them here grants
/// nothing, and only a host approval matching a declared request through the
/// Host Capability Broker can produce an effective grant. The schema is closed
/// for `manifest/v1`; [`PackageManifest::parse_str`],
/// [`PackageManifest::parse_file`] and [`PackageManifest::validate`] reject
/// unknown fields, unsupported versions, engines, kinds or slots and invalid
/// paths fail-closed before package code runs. [`PackageManifest::resolve_entry`]
/// confines the declared entry path to a package root before loading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageManifest {
    version: ManifestVersion,
    id: PackageId,
    kind: PackageKind,
    package_version: PackageVersion,
    api_version: HostApiVersion,
    engine: PackageEngine,
    entry: EntryPath,
    ui: Option<PackageUiDeclaration>,
    provides: Vec<ServiceName>,
    requires: Vec<ServiceName>,
    optional_requires: Vec<ServiceName>,
    capabilities: CapabilityDeclaration,
    execution: ExecutionPolicy,
    metadata: PackageMetadata,
    declarations: PackageDeclarations,
    config: ConfigSchema,
}

impl PackageManifest {
    /// Creates a version 1 manifest with current host API and engine defaults.
    ///
    /// The new manifest declares no UI, services, capabilities, background
    /// work, metadata, public interface or config settings, and uses the
    /// single-instance execution policy.
    pub fn new(
        id: PackageId,
        kind: PackageKind,
        package_version: PackageVersion,
        entry: EntryPath,
    ) -> Self {
        Self {
            version: ManifestVersion::CURRENT,
            id,
            kind,
            package_version,
            api_version: HostApiVersion::CURRENT,
            engine: PackageEngine::CURRENT,
            entry,
            ui: None,
            provides: Vec::new(),
            requires: Vec::new(),
            optional_requires: Vec::new(),
            capabilities: CapabilityDeclaration::empty(),
            execution: ExecutionPolicy::default(),
            metadata: PackageMetadata::empty(),
            declarations: PackageDeclarations::empty(),
            config: ConfigSchema::empty(),
        }
    }

    /// Sets the declared `ui/v1` protocol and frontend slots.
    pub fn with_ui(mut self, ui: PackageUiDeclaration) -> Self {
        self.ui = Some(ui);
        self
    }

    /// Adds one provided service name; duplicates collapse and order is stable.
    pub fn provide(mut self, name: ServiceName) -> Self {
        push_sorted_unique(&mut self.provides, name);
        self
    }

    /// Adds one required service name; duplicates collapse and order is stable.
    pub fn require(mut self, name: ServiceName) -> Self {
        push_sorted_unique(&mut self.requires, name);
        self
    }

    /// Adds one optional injected service name; duplicates collapse and order
    /// is stable.
    pub fn optional_require(mut self, name: ServiceName) -> Self {
        push_sorted_unique(&mut self.optional_requires, name);
        self
    }

    /// Sets the declared capability requests. Requests never grant authority.
    pub fn with_capabilities(mut self, capabilities: CapabilityDeclaration) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Sets the declared instance and background execution policy.
    pub fn with_execution(mut self, execution: ExecutionPolicy) -> Self {
        self.execution = execution;
        self
    }

    /// Sets the bounded package metadata.
    pub fn with_metadata(mut self, metadata: PackageMetadata) -> Self {
        self.metadata = metadata;
        self
    }

    /// Sets the bounded public command, event and service metadata.
    pub fn with_declarations(mut self, declarations: PackageDeclarations) -> Self {
        self.declarations = declarations;
        self
    }

    /// Sets the declared app configuration schema.
    pub fn with_config(mut self, config: ConfigSchema) -> Self {
        self.config = config;
        self
    }

    /// Returns the manifest schema version carried by this manifest.
    pub const fn version(&self) -> ManifestVersion {
        self.version
    }

    /// Returns the package identity.
    pub fn id(&self) -> &PackageId {
        &self.id
    }

    /// Returns the closed package role.
    pub const fn kind(&self) -> PackageKind {
        self.kind
    }

    /// Returns the package release version.
    pub fn package_version(&self) -> &PackageVersion {
        &self.package_version
    }

    /// Returns the host API version the package requires.
    pub const fn api_version(&self) -> HostApiVersion {
        self.api_version
    }

    /// Returns the Lua engine the package entry runs on.
    pub const fn engine(&self) -> PackageEngine {
        self.engine
    }

    /// Returns the bounded package-relative entry path shape.
    pub fn entry(&self) -> &EntryPath {
        &self.entry
    }

    /// Returns the optional declared `ui/v1` protocol and slots.
    pub fn ui(&self) -> Option<&PackageUiDeclaration> {
        self.ui.as_ref()
    }

    /// Returns provided service names in stable order.
    pub fn provides(&self) -> &[ServiceName] {
        &self.provides
    }

    /// Returns required service names in stable order.
    pub fn requires(&self) -> &[ServiceName] {
        &self.requires
    }

    /// Returns optional injected service names in stable order.
    pub fn optional_requires(&self) -> &[ServiceName] {
        &self.optional_requires
    }

    /// Returns the declared capability requests.
    pub fn capabilities(&self) -> &CapabilityDeclaration {
        &self.capabilities
    }

    /// Returns the declared execution policy.
    pub const fn execution(&self) -> &ExecutionPolicy {
        &self.execution
    }

    /// Returns the bounded package metadata.
    pub fn metadata(&self) -> &PackageMetadata {
        &self.metadata
    }

    /// Returns the bounded public interface declarations.
    pub fn declarations(&self) -> &PackageDeclarations {
        &self.declarations
    }

    /// Returns the declared app configuration schema.
    pub fn config(&self) -> &ConfigSchema {
        &self.config
    }
}

fn push_sorted_unique(names: &mut Vec<ServiceName>, name: ServiceName) {
    match names.binary_search(&name) {
        Ok(_) => {}
        Err(index) => names.insert(index, name),
    }
}
