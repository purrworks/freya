//! Manifest UI, execution, metadata, interface and config schema declarations.

use std::collections::BTreeSet;
use std::fmt;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::ui::{UiProtocolVersion, UiSlot};

use super::identity::{validate_display_text, validate_identifier, SettingKey};

/// Declared `ui/v1` protocol version and frontend slots of a package.
///
/// Declared slots are manifest metadata describing which semantic slots the
/// package intends to contribute to; they never grant slot access. The runtime
/// still enforces package role slot policy and validates every committed view
/// registration. The parser rejects unknown protocol versions or slots, and a
/// plugin or skill declaring an unauthorized slot such as `main` fails before
/// activation. An app package may declare every closed [`UiSlot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageUiDeclaration {
    protocol_version: UiProtocolVersion,
    slots: Vec<UiSlot>,
}

impl PackageUiDeclaration {
    /// Creates a declared UI contract with stable sorted unique slots.
    pub fn new(
        protocol_version: UiProtocolVersion,
        slots: impl IntoIterator<Item = UiSlot>,
    ) -> Self {
        let slots: BTreeSet<UiSlot> = slots.into_iter().collect();
        Self {
            protocol_version,
            slots: slots.into_iter().collect(),
        }
    }

    /// Returns the declared UI protocol version.
    pub const fn protocol_version(&self) -> UiProtocolVersion {
        self.protocol_version
    }

    /// Returns the declared slots in stable order.
    pub fn slots(&self) -> &[UiSlot] {
        &self.slots
    }

    /// Returns whether `slot` is declared by the package.
    pub fn declares_slot(&self, slot: UiSlot) -> bool {
        self.slots.binary_search(&slot).is_ok()
    }
}

/// Whether an app package may run one or multiple concurrent instances.
///
/// Only an [`PackageKind::App`](crate::manifest::PackageKind::App) owns app
/// instances. The default is [`InstancePolicy::Single`]; multiple instances
/// are opt-in. The parser rejects instance policy declarations on non-app
/// package kinds, and the launcher enforces the policy when it exists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InstancePolicy {
    /// The app runs at most one instance at a time.
    #[default]
    Single,
    /// The app may run several concurrent instances.
    Multiple,
}

impl InstancePolicy {
    /// Returns the stable lowercase policy spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Multiple => "multiple",
        }
    }
}

impl fmt::Display for InstancePolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Declared instance and background execution policy of a package.
///
/// The policy is declarative metadata for the parser, loader and launcher. It
/// grants no authority: capability requests still require host approval, and
/// the runtime enforces instance count and cancellation when the launcher and
/// package loader exist. Background work is denied by default so a package
/// opts in explicitly before it may spawn tasks outside a run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecutionPolicy {
    instances: InstancePolicy,
    background_allowed: bool,
}

impl ExecutionPolicy {
    /// Creates an execution policy from an instance policy and background flag.
    pub const fn new(instances: InstancePolicy, background_allowed: bool) -> Self {
        Self {
            instances,
            background_allowed,
        }
    }

    /// Returns whether one or multiple app instances are allowed.
    pub const fn instances(&self) -> InstancePolicy {
        self.instances
    }

    /// Returns whether the package may run background work after activation.
    pub const fn background_allowed(&self) -> bool {
        self.background_allowed
    }
}

/// Bounded human-readable metadata of one package.
///
/// Titles and descriptions are optional display text owned by the package
/// manifest. Empty or whitespace-only present values, ASCII control characters
/// and values over [`PackageMetadata::MAX_TITLE_BYTES`] or
/// [`PackageMetadata::MAX_DESCRIPTION_BYTES`] are rejected. Metadata never
/// contains authority or executable behavior.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageMetadata {
    title: Option<String>,
    description: Option<String>,
}

impl PackageMetadata {
    /// Maximum UTF-8 byte length of a package title.
    pub const MAX_TITLE_BYTES: usize = 128;
    /// Maximum UTF-8 byte length of a package description.
    pub const MAX_DESCRIPTION_BYTES: usize = 1024;

    /// Creates an empty metadata value with neither title nor description.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Creates optional bounded package metadata.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when a provided title or
    /// description is empty or whitespace only, exceeds its byte bound or
    /// contains an ASCII control character.
    pub fn new(title: Option<&str>, description: Option<&str>) -> Result<Self, RuntimeError> {
        let title = match title {
            Some(value) => {
                validate_display_text("package title", value, Self::MAX_TITLE_BYTES)?;
                Some(value.to_owned())
            }
            None => None,
        };
        let description = match description {
            Some(value) => {
                validate_display_text("package description", value, Self::MAX_DESCRIPTION_BYTES)?;
                Some(value.to_owned())
            }
            None => None,
        };
        Ok(Self { title, description })
    }

    /// Returns the optional package title.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Returns the optional package description.
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Returns whether neither title nor description is present.
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.description.is_none()
    }
}

/// One bounded public command, event or provided-service declaration.
///
/// The name is a bounded lowercase dot-separated ASCII identifier and the
/// optional description is bounded display text. Declarations are metadata
/// only: they describe the package's public surface for discovery and
/// diagnostics and never register a command, event or service. Structured
/// schema maps for these declarations are not part of `manifest/v1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredSymbol {
    name: String,
    description: Option<String>,
}

impl DeclaredSymbol {
    /// Maximum UTF-8 byte length of a declared symbol name.
    pub const MAX_NAME_BYTES: usize = 256;
    /// Maximum UTF-8 byte length of a declared symbol description.
    pub const MAX_DESCRIPTION_BYTES: usize = 512;

    /// Creates one bounded declaration.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `name` is empty,
    /// oversized or not a lowercase dot-separated ASCII identifier, or when a
    /// provided description is empty, oversized or contains an ASCII control
    /// character.
    pub fn new(name: impl Into<String>, description: Option<&str>) -> Result<Self, RuntimeError> {
        let name = name.into();
        validate_identifier("declared interface name", &name, Self::MAX_NAME_BYTES)?;
        let description = match description {
            Some(value) => {
                validate_display_text(
                    "declared interface description",
                    value,
                    Self::MAX_DESCRIPTION_BYTES,
                )?;
                Some(value.to_owned())
            }
            None => None,
        };
        Ok(Self { name, description })
    }

    /// Returns the declared symbol name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the optional bounded description.
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }
}

/// Bounded public interface metadata declared by a package manifest.
///
/// Commands, events and provided services are recorded as separate sorted
/// lists of [`DeclaredSymbol`] metadata. Names must be unique within each list;
/// a duplicate declaration is rejected instead of silently replacing another.
/// The declaration is descriptive metadata only and registers nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageDeclarations {
    commands: Vec<DeclaredSymbol>,
    events: Vec<DeclaredSymbol>,
    services: Vec<DeclaredSymbol>,
}

impl PackageDeclarations {
    /// Creates empty public interface metadata.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Creates declaration metadata from three symbol lists.
    ///
    /// Each list is sorted by symbol name for stable equality and duplicate
    /// names within one list are rejected.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when one list contains a
    /// duplicate command, event or service name.
    pub fn new(
        commands: impl IntoIterator<Item = DeclaredSymbol>,
        events: impl IntoIterator<Item = DeclaredSymbol>,
        services: impl IntoIterator<Item = DeclaredSymbol>,
    ) -> Result<Self, RuntimeError> {
        Ok(Self {
            commands: sorted_unique_symbols("declared command", commands)?,
            events: sorted_unique_symbols("declared event", events)?,
            services: sorted_unique_symbols("declared service", services)?,
        })
    }

    /// Returns declared app commands in stable name order.
    pub fn commands(&self) -> &[DeclaredSymbol] {
        &self.commands
    }

    /// Returns declared public events in stable name order.
    pub fn events(&self) -> &[DeclaredSymbol] {
        &self.events
    }

    /// Returns declared provided services in stable name order.
    pub fn services(&self) -> &[DeclaredSymbol] {
        &self.services
    }

    /// Returns whether no command, event or service is declared.
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty() && self.events.is_empty() && self.services.is_empty()
    }
}

fn sorted_unique_symbols(
    kind: &str,
    symbols: impl IntoIterator<Item = DeclaredSymbol>,
) -> Result<Vec<DeclaredSymbol>, RuntimeError> {
    let mut symbols: Vec<DeclaredSymbol> = symbols.into_iter().collect();
    symbols.sort_by(|left, right| left.name.cmp(&right.name));
    if symbols.windows(2).any(|pair| pair[0].name == pair[1].name) {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} names must be unique within one manifest"),
        ));
    }
    Ok(symbols)
}

/// Closed value kind vocabulary of an app configuration setting.
///
/// Kinds map to the bounded
/// [`HostValue`](freya_lua_host::HostValue) shapes a setting may hold. They
/// stay generic platform data: no chat, persona, agent or vendor-specific
/// setting types exist in the manifest schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SettingKind {
    /// A boolean value.
    Bool,
    /// A signed integer value.
    Integer,
    /// A finite floating-point value.
    Float,
    /// A UTF-8 string value.
    String,
    /// An ordered array of bounded host values.
    Array,
    /// A string-keyed map of bounded host values.
    Map,
}

impl SettingKind {
    /// Returns the stable lowercase kind spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Integer => "integer",
            Self::Float => "float",
            Self::String => "string",
            Self::Array => "array",
            Self::Map => "map",
        }
    }
}

impl fmt::Display for SettingKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One declared app-scoped setting key and bounded value kind.
///
/// The key is shared with profile app settings values, while the kind states
/// the expected bounded [`HostValue`](freya_lua_host::HostValue) shape. The
/// declaration is schema metadata checked by the manifest validator; the
/// later profile loader validates stored values against it. It never holds a
/// value, never grants authority and never defines an app's settings UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingDeclaration {
    key: SettingKey,
    kind: SettingKind,
    required: bool,
    description: Option<String>,
}

impl SettingDeclaration {
    /// Maximum UTF-8 byte length of a setting description.
    pub const MAX_DESCRIPTION_BYTES: usize = 1024;

    /// Creates one bounded setting declaration.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when a provided
    /// description is empty, oversized or contains an ASCII control character.
    pub fn new(
        key: SettingKey,
        kind: SettingKind,
        required: bool,
        description: Option<&str>,
    ) -> Result<Self, RuntimeError> {
        let description = match description {
            Some(value) => {
                validate_display_text("setting description", value, Self::MAX_DESCRIPTION_BYTES)?;
                Some(value.to_owned())
            }
            None => None,
        };
        Ok(Self {
            key,
            kind,
            required,
            description,
        })
    }

    /// Returns the setting key.
    pub fn key(&self) -> &SettingKey {
        &self.key
    }

    /// Returns the expected bounded value kind.
    pub const fn kind(&self) -> SettingKind {
        self.kind
    }

    /// Returns whether the profile must provide this setting.
    pub const fn is_required(&self) -> bool {
        self.required
    }

    /// Returns the optional bounded description.
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }
}

/// Declared app configuration schema of one package manifest.
///
/// The schema names bounded setting keys and kinds the owning Lua package
/// expects in a host profile's app-scoped settings; it does not store values,
/// parse profile files or describe settings UI. Manifest validation checks the
/// declared keys and kinds; matching profile values and their validation are
/// implemented in [`crate::profile`]. Settings are sorted by key and duplicate
/// keys are rejected fail-closed; settings UI remains a later milestone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigSchema {
    settings: Vec<SettingDeclaration>,
}

impl ConfigSchema {
    /// Creates an empty configuration schema.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Creates a configuration schema from setting declarations.
    ///
    /// Declarations are sorted by key for stable equality.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when two declarations use
    /// the same setting key.
    pub fn new(
        settings: impl IntoIterator<Item = SettingDeclaration>,
    ) -> Result<Self, RuntimeError> {
        let mut settings: Vec<SettingDeclaration> = settings.into_iter().collect();
        settings.sort_by(|left, right| left.key.cmp(&right.key));
        if settings.windows(2).any(|pair| pair[0].key == pair[1].key) {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "config schema setting keys must be unique within one manifest",
            ));
        }
        Ok(Self { settings })
    }

    /// Returns declared settings in stable key order.
    pub fn settings(&self) -> &[SettingDeclaration] {
        &self.settings
    }

    /// Returns the declaration for `key`, if declared.
    pub fn get(&self, key: &SettingKey) -> Option<&SettingDeclaration> {
        self.settings
            .binary_search_by(|setting| setting.key.cmp(key))
            .ok()
            .map(|index| &self.settings[index])
    }

    /// Returns whether no setting is declared.
    pub fn is_empty(&self) -> bool {
        self.settings.is_empty()
    }
}
