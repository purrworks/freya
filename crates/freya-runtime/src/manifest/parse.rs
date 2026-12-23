//! Strict `manifest/v1` text parsing and manifest validation.
//!
//! [`PackageManifest::parse_str`] and [`PackageManifest::parse_file`] parse the
//! closed `app.toml` subset documented for `manifest/v1` and validate every
//! field before any package code runs. Unknown fields, unknown tables,
//! duplicate keys and table headers, wrong value types, unsupported schema,
//! host API, engine or UI protocol versions, invalid identifiers, duplicate or
//! conflicting service declarations, unauthorized UI slots, invalid config
//! schema shapes and path escapes fail closed with a structured
//! [`RuntimeError`] carrying a line, column and field path where a source
//! position exists.
//!
//! Parsing reads manifest data only. It resolves no entry path, reads no
//! package source, executes no Lua or package code, declares nothing in the
//! Host Capability Broker and grants no authority. Capability declarations
//! remain requests inside the parsed [`CapabilityDeclaration`].

use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::capability::{
    CapabilityDeclaration, CapabilityRequest, CapabilityVersion, NetworkHost, StorageScope,
};
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::ui::{UiProtocolVersion, UiSlot};

use super::declaration::{
    ConfigSchema, DeclaredSymbol, ExecutionPolicy, InstancePolicy, PackageDeclarations,
    PackageMetadata, PackageUiDeclaration, SettingDeclaration, SettingKind,
};
use super::identity::{
    validate_display_text, EntryPath, PackageId, PackageVersion, ServiceName, SettingKey,
};
use super::package::PackageManifest;
use super::protocol::{HostApiVersion, ManifestVersion, PackageEngine, PackageKind};
use super::syntax::{
    error_at, parse_document, Document, Field, SourcePosition, SpannedValue, ValueKind,
};

impl PackageManifest {
    /// Maximum UTF-8 byte length of a manifest text accepted by
    /// [`PackageManifest::parse_str`] and [`PackageManifest::parse_file`].
    pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;

    /// Parses and validates a `manifest/v1` package manifest from text.
    ///
    /// The accepted text format is the closed `app.toml` subset: root
    /// key-value pairs before single-level table headers, lowercase bare keys,
    /// double-quoted basic strings, decimal integers, booleans, arrays and
    /// single-line inline tables. The parser rejects unknown tables or fields,
    /// duplicate keys, table headers and inline keys, wrong value types and
    /// unsupported TOML features fail-closed. Array and inline-table value
    /// nesting is bounded to 16 levels; deeper input fails with
    /// [`RuntimeErrorCode::ManifestInvalid`] carrying the source position
    /// instead of recursing without bound. Validation covers schema, host
    /// API, engine and UI protocol versions, package identity and kind,
    /// relative entry path shape and confinement, UI slot policy, service
    /// declaration uniqueness and required/optional disjointness, capability
    /// request shape, execution policy by kind, metadata bounds, declaration
    /// metadata bounds and uniqueness, and config schema shape and uniqueness.
    ///
    /// Parsing is data-only: it executes no Lua or package code, performs no
    /// package discovery and does not resolve the entry path under a package
    /// root. Call [`PackageManifest::resolve_entry`] with the package root
    /// before loading package code. Requested capabilities are recorded as
    /// requests only and grant nothing.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ManifestInvalid`] for malformed text,
    /// schema violations, duplicate or conflicting declarations and invalid
    /// values, [`RuntimeErrorCode::ManifestUnsupported`] for an unsupported
    /// manifest schema, host API, engine or UI protocol version, and
    /// [`RuntimeErrorCode::ManifestPathEscape`] for an absolute or traversing
    /// entry path. Source errors carry a manifest line, column and field path.
    pub fn parse_str(source: &str) -> Result<Self, RuntimeError> {
        if source.len() > Self::MAX_MANIFEST_BYTES {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ManifestInvalid,
                format!(
                    "manifest exceeds the {} byte limit",
                    Self::MAX_MANIFEST_BYTES
                ),
            ));
        }
        let document = parse_document(source)?;
        Self::from_document(&document)
    }

    /// Reads a bounded manifest file and parses it as `manifest/v1` text.
    ///
    /// The file is read with a hard [`PackageManifest::MAX_MANIFEST_BYTES`]
    /// limit and must be valid UTF-8. Parsing rules and validation are the
    /// same as [`PackageManifest::parse_str`]; the file path is included in
    /// error messages without changing the stable error code.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ManifestInvalid`] when the file cannot be
    /// opened or read, exceeds the byte limit or is not UTF-8, plus every
    /// parse and validation error of [`PackageManifest::parse_str`].
    pub fn parse_file(path: impl AsRef<Path>) -> Result<Self, RuntimeError> {
        let path = path.as_ref();
        let display = path.display();
        let file = File::open(path).map_err(|error| {
            RuntimeError::new(
                RuntimeErrorCode::ManifestInvalid,
                format!("cannot open manifest `{display}`: {error}"),
            )
        })?;
        let mut reader = file.take((Self::MAX_MANIFEST_BYTES as u64) + 1);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).map_err(|error| {
            RuntimeError::new(
                RuntimeErrorCode::ManifestInvalid,
                format!("cannot read manifest `{display}`: {error}"),
            )
        })?;
        if bytes.len() > Self::MAX_MANIFEST_BYTES {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ManifestInvalid,
                format!(
                    "manifest `{display}` exceeds the {} byte limit",
                    Self::MAX_MANIFEST_BYTES
                ),
            ));
        }
        let source = String::from_utf8(bytes).map_err(|_| {
            RuntimeError::new(
                RuntimeErrorCode::ManifestInvalid,
                format!("manifest `{display}` is not valid UTF-8"),
            )
        })?;
        Self::parse_str(&source).map_err(|error| {
            RuntimeError::new(
                error.code(),
                format!("manifest `{display}`: {}", error.message()),
            )
        })
    }

    /// Validates this manifest against the closed `manifest/v1` contract.
    ///
    /// This revalidates manifests built through [`PackageManifest::new`] and
    /// its builders before they are used. It checks current schema, host API,
    /// engine, capability declaration and UI protocol versions, entry path
    /// shape and confinement, UI slot policy by package kind, execution
    /// instance policy by package kind and required/optional service
    /// disjointness. It performs no filesystem access, package discovery, Lua
    /// execution or capability grant.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ManifestUnsupported`] for an unsupported
    /// version marker, [`RuntimeErrorCode::ManifestPathEscape`] for an
    /// absolute, traversing or otherwise escaping entry path and
    /// [`RuntimeErrorCode::ManifestInvalid`] for invalid slot, execution or
    /// service policy combinations.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.version() != ManifestVersion::CURRENT {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ManifestUnsupported,
                format!(
                    "unsupported manifest schema version `{}`; expected `{}`",
                    self.version(),
                    ManifestVersion::CURRENT
                ),
            ));
        }
        if self.api_version() != HostApiVersion::CURRENT {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ManifestUnsupported,
                format!(
                    "unsupported host api version `{}`; expected `{}`",
                    self.api_version(),
                    HostApiVersion::CURRENT
                ),
            ));
        }
        if self.engine() != PackageEngine::CURRENT {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ManifestUnsupported,
                format!(
                    "unsupported package engine `{}`; expected `{}`",
                    self.engine(),
                    PackageEngine::CURRENT
                ),
            ));
        }
        if self.capabilities().version() != CapabilityVersion::CURRENT {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ManifestUnsupported,
                format!(
                    "unsupported capability declaration version `{}`; expected `{}`",
                    self.capabilities().version(),
                    CapabilityVersion::CURRENT
                ),
            ));
        }
        self.entry().validate_relative()?;
        if let Some(ui) = self.ui() {
            if ui.protocol_version() != UiProtocolVersion::CURRENT {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::ManifestUnsupported,
                    format!(
                        "unsupported ui protocol version `{}`; expected `{}`",
                        ui.protocol_version(),
                        UiProtocolVersion::CURRENT
                    ),
                ));
            }
            for slot in ui.slots() {
                if !slot_allowed_for_kind(self.kind(), *slot) {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::ManifestInvalid,
                        format!(
                            "package kind `{}` may not declare ui slot `{slot}`; only app packages may declare `main`",
                            self.kind()
                        ),
                    ));
                }
            }
        }
        if self.kind() != PackageKind::App && self.execution().instances() != InstancePolicy::Single
        {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ManifestInvalid,
                format!(
                    "package kind `{}` may not declare multiple instances; only app packages own instances",
                    self.kind()
                ),
            ));
        }
        validate_service_sets(self.requires(), self.optional_requires())?;
        Ok(())
    }

    fn from_document(document: &Document) -> Result<Self, RuntimeError> {
        for table in &document.tables {
            if !is_known_table(&table.name) {
                return Err(invalid_at(
                    table.position,
                    format!("unknown table `{}`", table.name),
                ));
            }
        }

        let mut schema: Option<ManifestVersion> = None;
        let mut id: Option<PackageId> = None;
        let mut kind: Option<PackageKind> = None;
        let mut package_version: Option<PackageVersion> = None;
        let mut api_version: Option<HostApiVersion> = None;
        let mut engine: Option<PackageEngine> = None;
        let mut entry: Option<EntryPath> = None;
        let mut ui_version: Option<UiProtocolVersion> = None;
        let mut ui_slots: Option<(Vec<UiSlot>, SourcePosition)> = None;
        let mut requires: Vec<ServiceName> = Vec::new();
        let mut optional_requires: Vec<ServiceName> = Vec::new();
        let mut optional_requires_position = SourcePosition { line: 1, column: 1 };
        let mut provides: Vec<ServiceName> = Vec::new();
        let mut capability_requests: Vec<CapabilityRequest> = Vec::new();
        let mut instance_policy: Option<(InstancePolicy, SourcePosition)> = None;
        let mut background_allowed = false;
        let mut metadata_title: Option<String> = None;
        let mut metadata_description: Option<String> = None;
        let mut commands: Vec<DeclaredSymbol> = Vec::new();
        let mut events: Vec<DeclaredSymbol> = Vec::new();
        let mut declared_services: Vec<DeclaredSymbol> = Vec::new();
        let mut settings: Vec<SettingDeclaration> = Vec::new();

        for field in &document.fields {
            let section = match &field.section {
                Some(section) => section.name.as_str(),
                None => "",
            };
            match section {
                "" => match field.key.as_str() {
                    "schema" => {
                        let value = expect_string(field, "schema")?;
                        if value != ManifestVersion::CURRENT.as_str() {
                            return Err(error_at(
                                RuntimeErrorCode::ManifestUnsupported,
                                field.value.position,
                                format!(
                                    "field `schema`: unsupported manifest schema version `{value}`; expected `{}`",
                                    ManifestVersion::CURRENT
                                ),
                            ));
                        }
                        schema = Some(ManifestVersion::V1);
                    }
                    "id" => {
                        let value = expect_string(field, "id")?;
                        id = Some(PackageId::new(value).map_err(|error| {
                            mapping_field_error(error, field.value.position, "id")
                        })?);
                    }
                    "kind" => {
                        let value = expect_string(field, "kind")?;
                        let parsed = parse_package_kind(&value).ok_or_else(|| {
                            invalid_at(
                                field.value.position,
                                format!(
                                    "field `kind`: unknown package kind `{value}`; expected `app`, `plugin` or `skill`"
                                ),
                            )
                        })?;
                        kind = Some(parsed);
                    }
                    "version" => {
                        let value = expect_string(field, "version")?;
                        package_version = Some(PackageVersion::new(value).map_err(|error| {
                            mapping_field_error(error, field.value.position, "version")
                        })?);
                    }
                    "api_version" => {
                        let value = expect_integer(field, "api_version")?;
                        if value != 1 {
                            return Err(error_at(
                                RuntimeErrorCode::ManifestUnsupported,
                                field.value.position,
                                format!(
                                    "field `api_version`: unsupported host api version `{value}`; expected `1`"
                                ),
                            ));
                        }
                        api_version = Some(HostApiVersion::V1);
                    }
                    "engine" => {
                        let value = expect_string(field, "engine")?;
                        if value != PackageEngine::CURRENT.as_str() {
                            return Err(error_at(
                                RuntimeErrorCode::ManifestUnsupported,
                                field.value.position,
                                format!(
                                    "field `engine`: unsupported package engine `{value}`; expected `{}`",
                                    PackageEngine::CURRENT
                                ),
                            ));
                        }
                        engine = Some(PackageEngine::Lua54);
                    }
                    "entry" => {
                        let value = expect_string(field, "entry")?;
                        let parsed = EntryPath::new(value).map_err(|error| {
                            mapping_field_error(error, field.value.position, "entry")
                        })?;
                        parsed.validate_relative().map_err(|error| {
                            mapping_field_error(error, field.value.position, "entry")
                        })?;
                        entry = Some(parsed);
                    }
                    "ui" => {
                        let value = expect_string(field, "ui")?;
                        if value != UiProtocolVersion::CURRENT.as_str() {
                            return Err(error_at(
                                RuntimeErrorCode::ManifestUnsupported,
                                field.value.position,
                                format!(
                                    "field `ui`: unsupported ui protocol version `{value}`; expected `{}`",
                                    UiProtocolVersion::CURRENT
                                ),
                            ));
                        }
                        ui_version = Some(UiProtocolVersion::V1);
                    }
                    "ui_slots" => {
                        ui_slots = Some((parse_ui_slots(field, "ui_slots")?, field.key_position));
                    }
                    "inject" => {
                        requires = parse_service_list(field, "inject")?;
                    }
                    "optional_inject" => {
                        optional_requires = parse_service_list(field, "optional_inject")?;
                        optional_requires_position = field.key_position;
                    }
                    "provide" => {
                        provides = parse_service_list(field, "provide")?;
                    }
                    other => {
                        return Err(invalid_at(
                            field.key_position,
                            format!("unknown field `{other}`"),
                        ));
                    }
                },
                "capabilities" => match field.key.as_str() {
                    "storage" => {
                        let value = expect_string(field, "capabilities.storage")?;
                        let scope = match value.as_str() {
                            "app" => StorageScope::App,
                            "instance" => StorageScope::Instance,
                            other => {
                                return Err(invalid_at(
                                    field.value.position,
                                    format!(
                                        "field `capabilities.storage`: unknown storage scope `{other}`; expected `app` or `instance`"
                                    ),
                                ));
                            }
                        };
                        capability_requests.push(CapabilityRequest::Storage(scope));
                    }
                    "network" => {
                        for host in parse_network_hosts(field, "capabilities.network")? {
                            capability_requests.push(CapabilityRequest::Network(host));
                        }
                    }
                    "process" => {
                        if expect_bool(field, "capabilities.process")? {
                            capability_requests.push(CapabilityRequest::Process);
                        }
                    }
                    "local_asset" => {
                        if expect_bool(field, "capabilities.local_asset")? {
                            capability_requests.push(CapabilityRequest::LocalAsset);
                        }
                    }
                    "model" => {
                        if expect_bool(field, "capabilities.model")? {
                            capability_requests.push(CapabilityRequest::Model);
                        }
                    }
                    "tool_call" => {
                        if expect_bool(field, "capabilities.tool_call")? {
                            capability_requests.push(CapabilityRequest::ToolCall);
                        }
                    }
                    other => {
                        return Err(invalid_at(
                            field.key_position,
                            format!("unknown field `{other}` in table `capabilities`"),
                        ));
                    }
                },
                "execution" => match field.key.as_str() {
                    "instances" => {
                        let value = expect_string(field, "execution.instances")?;
                        let parsed = parse_instance_policy(&value).ok_or_else(|| {
                            invalid_at(
                                field.value.position,
                                format!(
                                    "field `execution.instances`: unknown instance policy `{value}`; expected `single` or `multiple`"
                                ),
                            )
                        })?;
                        instance_policy = Some((parsed, field.value.position));
                    }
                    "background" => {
                        background_allowed = expect_bool(field, "execution.background")?;
                    }
                    other => {
                        return Err(invalid_at(
                            field.key_position,
                            format!("unknown field `{other}` in table `execution`"),
                        ));
                    }
                },
                "metadata" => match field.key.as_str() {
                    "title" => {
                        let value = expect_string(field, "metadata.title")?;
                        validate_display_text(
                            "package title",
                            &value,
                            PackageMetadata::MAX_TITLE_BYTES,
                        )
                        .map_err(|error| {
                            mapping_field_error(error, field.value.position, "metadata.title")
                        })?;
                        metadata_title = Some(value);
                    }
                    "description" => {
                        let value = expect_string(field, "metadata.description")?;
                        validate_display_text(
                            "package description",
                            &value,
                            PackageMetadata::MAX_DESCRIPTION_BYTES,
                        )
                        .map_err(|error| {
                            mapping_field_error(error, field.value.position, "metadata.description")
                        })?;
                        metadata_description = Some(value);
                    }
                    other => {
                        return Err(invalid_at(
                            field.key_position,
                            format!("unknown field `{other}` in table `metadata`"),
                        ));
                    }
                },
                "declarations" => match field.key.as_str() {
                    "commands" => {
                        commands = parse_declared_symbols(field, "declarations.commands")?;
                    }
                    "events" => {
                        events = parse_declared_symbols(field, "declarations.events")?;
                    }
                    "services" => {
                        declared_services = parse_declared_symbols(field, "declarations.services")?;
                    }
                    other => {
                        return Err(invalid_at(
                            field.key_position,
                            format!("unknown field `{other}` in table `declarations`"),
                        ));
                    }
                },
                "config" => match field.key.as_str() {
                    "settings" => {
                        settings = parse_settings(field, "config.settings")?;
                    }
                    other => {
                        return Err(invalid_at(
                            field.key_position,
                            format!("unknown field `{other}` in table `config`"),
                        ));
                    }
                },
                other => {
                    return Err(invalid_at(
                        field.key_position,
                        format!("unknown table `{other}`"),
                    ));
                }
            }
        }

        require_field(schema, "schema")?;
        let id = require_field(id, "id")?;
        let kind = require_field(kind, "kind")?;
        let package_version = require_field(package_version, "version")?;
        require_field(api_version, "api_version")?;
        require_field(engine, "engine")?;
        let entry = require_field(entry, "entry")?;

        let ui = match (ui_version, ui_slots) {
            (Some(version), Some((slots, position))) => {
                for slot in &slots {
                    if !slot_allowed_for_kind(kind, *slot) {
                        return Err(invalid_at(
                            position,
                            format!(
                                "field `ui_slots`: package kind `{kind}` may not declare ui slot `{slot}`; only app packages may declare `main`"
                            ),
                        ));
                    }
                }
                Some(PackageUiDeclaration::new(version, slots))
            }
            (Some(version), None) => Some(PackageUiDeclaration::new(version, [])),
            (None, Some((_, position))) => {
                return Err(invalid_at(position, "field `ui_slots` requires field `ui`"));
            }
            (None, None) => None,
        };

        let instances = match instance_policy {
            Some((policy, position)) => {
                if kind != PackageKind::App {
                    return Err(invalid_at(
                        position,
                        format!(
                            "field `execution.instances`: package kind `{kind}` may not declare an instance policy; only app packages own instances"
                        ),
                    ));
                }
                policy
            }
            None => InstancePolicy::Single,
        };
        let execution = ExecutionPolicy::new(instances, background_allowed);

        for service in &requires {
            if optional_requires.contains(service) {
                return Err(invalid_at(
                    optional_requires_position,
                    format!(
                        "field `optional_inject`: service `{service}` must not also be declared in `inject`"
                    ),
                ));
            }
        }

        let metadata =
            PackageMetadata::new(metadata_title.as_deref(), metadata_description.as_deref())
                .map_err(|error| {
                    RuntimeError::new(
                        RuntimeErrorCode::ManifestInvalid,
                        format!("manifest metadata: {}", error.message()),
                    )
                })?;
        let declarations =
            PackageDeclarations::new(commands, events, declared_services).map_err(|error| {
                RuntimeError::new(
                    RuntimeErrorCode::ManifestInvalid,
                    format!("manifest declarations: {}", error.message()),
                )
            })?;
        let config = ConfigSchema::new(settings).map_err(|error| {
            RuntimeError::new(
                RuntimeErrorCode::ManifestInvalid,
                format!("manifest config: {}", error.message()),
            )
        })?;

        let capabilities = CapabilityDeclaration::new(capability_requests);
        let mut manifest = PackageManifest::new(id, kind, package_version, entry);
        if let Some(ui) = ui {
            manifest = manifest.with_ui(ui);
        }
        for name in provides {
            manifest = manifest.provide(name);
        }
        for name in requires {
            manifest = manifest.require(name);
        }
        for name in optional_requires {
            manifest = manifest.optional_require(name);
        }
        manifest = manifest
            .with_capabilities(capabilities)
            .with_execution(execution)
            .with_metadata(metadata)
            .with_declarations(declarations)
            .with_config(config);
        manifest.validate()?;
        Ok(manifest)
    }
}

fn is_known_table(name: &str) -> bool {
    matches!(
        name,
        "capabilities" | "execution" | "metadata" | "declarations" | "config"
    )
}

fn slot_allowed_for_kind(kind: PackageKind, slot: UiSlot) -> bool {
    kind == PackageKind::App || slot != UiSlot::Main
}

fn validate_service_sets(
    requires: &[ServiceName],
    optional_requires: &[ServiceName],
) -> Result<(), RuntimeError> {
    for service in requires {
        if optional_requires.contains(service) {
            return Err(RuntimeError::new(
                RuntimeErrorCode::ManifestInvalid,
                format!("service `{service}` is both required and optionally required"),
            ));
        }
    }
    Ok(())
}

fn parse_package_kind(value: &str) -> Option<PackageKind> {
    match value {
        "app" => Some(PackageKind::App),
        "plugin" => Some(PackageKind::Plugin),
        "skill" => Some(PackageKind::Skill),
        _ => None,
    }
}

fn parse_instance_policy(value: &str) -> Option<InstancePolicy> {
    match value {
        "single" => Some(InstancePolicy::Single),
        "multiple" => Some(InstancePolicy::Multiple),
        _ => None,
    }
}

fn parse_setting_kind(value: &str) -> Option<SettingKind> {
    match value {
        "bool" => Some(SettingKind::Bool),
        "integer" => Some(SettingKind::Integer),
        "float" => Some(SettingKind::Float),
        "string" => Some(SettingKind::String),
        "array" => Some(SettingKind::Array),
        "map" => Some(SettingKind::Map),
        _ => None,
    }
}

fn invalid_at(position: SourcePosition, message: impl fmt::Display) -> RuntimeError {
    error_at(RuntimeErrorCode::ManifestInvalid, position, message)
}

fn mapping_field_error(
    error: RuntimeError,
    position: SourcePosition,
    field_path: &str,
) -> RuntimeError {
    let code = match error.code() {
        RuntimeErrorCode::InvalidArgument => RuntimeErrorCode::ManifestInvalid,
        code => code,
    };
    error_at(
        code,
        position,
        format!("field `{field_path}`: {}", error.message()),
    )
}

fn require_field<T>(value: Option<T>, field: &str) -> Result<T, RuntimeError> {
    match value {
        Some(value) => Ok(value),
        None => Err(RuntimeError::new(
            RuntimeErrorCode::ManifestInvalid,
            format!("manifest is missing required field `{field}`"),
        )),
    }
}

fn expect_string(field: &Field, field_path: &str) -> Result<String, RuntimeError> {
    Ok(expect_string_value(&field.value, field_path)?.to_owned())
}

fn expect_string_value<'a>(
    value: &'a SpannedValue,
    field_path: &str,
) -> Result<&'a str, RuntimeError> {
    match &value.kind {
        ValueKind::String(text) => Ok(text.as_str()),
        _ => Err(invalid_at(
            value.position,
            format!("field `{field_path}` must be a string"),
        )),
    }
}

fn expect_bool(field: &Field, field_path: &str) -> Result<bool, RuntimeError> {
    match &field.value.kind {
        ValueKind::Bool(value) => Ok(*value),
        _ => Err(invalid_at(
            field.value.position,
            format!("field `{field_path}` must be a boolean"),
        )),
    }
}

fn expect_integer(field: &Field, field_path: &str) -> Result<i64, RuntimeError> {
    match &field.value.kind {
        ValueKind::Integer(value) => Ok(*value),
        _ => Err(invalid_at(
            field.value.position,
            format!("field `{field_path}` must be an integer"),
        )),
    }
}

fn expect_array<'a>(
    field: &'a Field,
    field_path: &str,
) -> Result<&'a [SpannedValue], RuntimeError> {
    match &field.value.kind {
        ValueKind::Array(values) => Ok(values.as_slice()),
        _ => Err(invalid_at(
            field.value.position,
            format!("field `{field_path}` must be an array"),
        )),
    }
}

fn expect_inline_table<'a>(
    value: &'a SpannedValue,
    field_path: &str,
) -> Result<&'a [Field], RuntimeError> {
    match &value.kind {
        ValueKind::InlineTable(entries) => Ok(entries.as_slice()),
        _ => Err(invalid_at(
            value.position,
            format!("field `{field_path}` must be an inline table"),
        )),
    }
}

fn parse_service_list(field: &Field, field_path: &str) -> Result<Vec<ServiceName>, RuntimeError> {
    let entries = expect_array(field, field_path)?;
    let mut services = Vec::with_capacity(entries.len());
    let mut seen: BTreeSet<ServiceName> = BTreeSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = format!("{field_path}[{index}]");
        let text = expect_string_value(entry, &entry_path)?;
        let service = ServiceName::new(text)
            .map_err(|error| mapping_field_error(error, entry.position, &entry_path))?;
        if seen.contains(&service) {
            return Err(invalid_at(
                entry.position,
                format!("field `{entry_path}`: duplicate service name `{service}`"),
            ));
        }
        seen.insert(service.clone());
        services.push(service);
    }
    Ok(services)
}

fn parse_ui_slots(field: &Field, field_path: &str) -> Result<Vec<UiSlot>, RuntimeError> {
    let entries = expect_array(field, field_path)?;
    let mut slots = Vec::with_capacity(entries.len());
    let mut seen: BTreeSet<UiSlot> = BTreeSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = format!("{field_path}[{index}]");
        let name = expect_string_value(entry, &entry_path)?;
        let slot = UiSlot::from_name(name).ok_or_else(|| {
            invalid_at(
                entry.position,
                format!(
                    "field `{entry_path}`: unknown ui slot `{name}`; expected `main`, `sidebar`, `panel` or `status`"
                ),
            )
        })?;
        if seen.contains(&slot) {
            return Err(invalid_at(
                entry.position,
                format!("field `{entry_path}`: duplicate ui slot `{name}`"),
            ));
        }
        seen.insert(slot);
        slots.push(slot);
    }
    Ok(slots)
}

fn parse_network_hosts(field: &Field, field_path: &str) -> Result<Vec<NetworkHost>, RuntimeError> {
    let entries = expect_array(field, field_path)?;
    let mut hosts = Vec::with_capacity(entries.len());
    let mut seen: BTreeSet<NetworkHost> = BTreeSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = format!("{field_path}[{index}]");
        let text = expect_string_value(entry, &entry_path)?;
        let host = NetworkHost::new(text)
            .map_err(|error| mapping_field_error(error, entry.position, &entry_path))?;
        if seen.contains(&host) {
            return Err(invalid_at(
                entry.position,
                format!("field `{entry_path}`: duplicate network host `{host}`"),
            ));
        }
        seen.insert(host.clone());
        hosts.push(host);
    }
    Ok(hosts)
}

fn parse_declared_symbols(
    field: &Field,
    field_path: &str,
) -> Result<Vec<DeclaredSymbol>, RuntimeError> {
    let entries = expect_array(field, field_path)?;
    let mut symbols = Vec::with_capacity(entries.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = format!("{field_path}[{index}]");
        let table = expect_inline_table(entry, &entry_path)?;
        let mut name: Option<String> = None;
        let mut description: Option<String> = None;
        for field in table {
            match field.key.as_str() {
                "name" => {
                    name = Some(expect_string(field, &format!("{entry_path}.name"))?);
                }
                "description" => {
                    description = Some(expect_string(field, &format!("{entry_path}.description"))?);
                }
                other => {
                    return Err(invalid_at(
                        field.key_position,
                        format!("unknown field `{other}` in `{entry_path}`"),
                    ));
                }
            }
        }
        let name = match name {
            Some(name) => name,
            None => {
                return Err(invalid_at(
                    entry.position,
                    format!("missing required field `name` in `{entry_path}`"),
                ));
            }
        };
        let symbol = DeclaredSymbol::new(name.clone(), description.as_deref())
            .map_err(|error| mapping_field_error(error, entry.position, &entry_path))?;
        if seen.contains(&name) {
            return Err(invalid_at(
                entry.position,
                format!("field `{field_path}` declares duplicate name `{name}`"),
            ));
        }
        seen.insert(name);
        symbols.push(symbol);
    }
    Ok(symbols)
}

fn parse_settings(
    field: &Field,
    field_path: &str,
) -> Result<Vec<SettingDeclaration>, RuntimeError> {
    let entries = expect_array(field, field_path)?;
    let mut settings = Vec::with_capacity(entries.len());
    let mut seen: BTreeSet<SettingKey> = BTreeSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = format!("{field_path}[{index}]");
        let table = expect_inline_table(entry, &entry_path)?;
        let mut key_text: Option<String> = None;
        let mut key_position = entry.position;
        let mut kind: Option<SettingKind> = None;
        let mut required = false;
        let mut description: Option<String> = None;
        for field in table {
            match field.key.as_str() {
                "key" => {
                    key_position = field.value.position;
                    key_text = Some(expect_string(field, &format!("{entry_path}.key"))?);
                }
                "kind" => {
                    let value = expect_string(field, &format!("{entry_path}.kind"))?;
                    kind = Some(parse_setting_kind(&value).ok_or_else(|| {
                        invalid_at(
                            field.value.position,
                            format!(
                                "field `{entry_path}.kind`: unknown setting kind `{value}`; expected `bool`, `integer`, `float`, `string`, `array` or `map`"
                            ),
                        )
                    })?);
                }
                "required" => {
                    required = expect_bool(field, &format!("{entry_path}.required"))?;
                }
                "description" => {
                    description = Some(expect_string(field, &format!("{entry_path}.description"))?);
                }
                other => {
                    return Err(invalid_at(
                        field.key_position,
                        format!("unknown field `{other}` in `{entry_path}`"),
                    ));
                }
            }
        }
        let key_text = match key_text {
            Some(key) => key,
            None => {
                return Err(invalid_at(
                    entry.position,
                    format!("missing required field `key` in `{entry_path}`"),
                ));
            }
        };
        let kind = match kind {
            Some(kind) => kind,
            None => {
                return Err(invalid_at(
                    entry.position,
                    format!("missing required field `kind` in `{entry_path}`"),
                ));
            }
        };
        let key = SettingKey::new(key_text).map_err(|error| {
            mapping_field_error(error, key_position, &format!("{entry_path}.key"))
        })?;
        let declaration =
            SettingDeclaration::new(key.clone(), kind, required, description.as_deref())
                .map_err(|error| mapping_field_error(error, entry.position, &entry_path))?;
        if seen.contains(&key) {
            return Err(invalid_at(
                entry.position,
                format!("field `{field_path}` declares duplicate setting key `{key}`"),
            ));
        }
        seen.insert(key);
        settings.push(declaration);
    }
    Ok(settings)
}
