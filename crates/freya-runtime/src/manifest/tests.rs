//! Unit tests for the `manifest/v1` package manifest schema contracts.

use std::fmt;

use crate::capability::{CapabilityDeclaration, CapabilityRequest, NetworkHost, StorageScope};
use crate::error::RuntimeErrorCode;
use crate::manifest::{
    ConfigSchema, DeclaredSymbol, EntryPath, ExecutionPolicy, HostApiVersion, InstancePolicy,
    ManifestVersion, PackageDeclarations, PackageEngine, PackageId, PackageKind, PackageManifest,
    PackageMetadata, PackageUiDeclaration, PackageVersion, ServiceName, SettingDeclaration,
    SettingKey, SettingKind,
};
use crate::ui::{UiProtocolVersion, UiSlot};
use crate::RuntimeError;

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_err<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> E {
    match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    }
}

fn expect_code<T>(result: Result<T, RuntimeError>, context: &str) {
    let error = expect_err(result, context);
    assert_eq!(
        error.code(),
        RuntimeErrorCode::InvalidArgument,
        "{context}: unexpected error code"
    );
    assert!(!error.message().is_empty(), "{context}: empty message");
}

fn package_id(value: &str) -> PackageId {
    expect_ok(PackageId::new(value), "valid package id")
}

fn package_version(value: &str) -> PackageVersion {
    expect_ok(PackageVersion::new(value), "valid package version")
}

fn entry_path(value: &str) -> EntryPath {
    expect_ok(EntryPath::new(value), "valid entry path")
}

fn service(value: &str) -> ServiceName {
    expect_ok(ServiceName::new(value), "valid service name")
}

fn setting_key(value: &str) -> SettingKey {
    expect_ok(SettingKey::new(value), "valid setting key")
}

fn symbol(name: &str, description: Option<&str>) -> DeclaredSymbol {
    expect_ok(
        DeclaredSymbol::new(name, description),
        "valid declared symbol",
    )
}

#[test]
fn manifest_version_host_api_engine_and_kinds_use_stable_spellings() {
    assert_eq!(ManifestVersion::V1.as_str(), "manifest/v1");
    assert_eq!(ManifestVersion::CURRENT, ManifestVersion::V1);
    assert_eq!(ManifestVersion::CURRENT.to_string(), "manifest/v1");

    assert_eq!(HostApiVersion::V1.as_str(), "1");
    assert_eq!(HostApiVersion::CURRENT, HostApiVersion::V1);
    assert_eq!(HostApiVersion::CURRENT.to_string(), "1");

    assert_eq!(PackageEngine::Lua54.as_str(), "lua5.4");
    assert_eq!(PackageEngine::CURRENT, PackageEngine::Lua54);
    assert_eq!(PackageEngine::CURRENT.to_string(), "lua5.4");

    let kinds = [
        (PackageKind::App, "app", true),
        (PackageKind::Plugin, "plugin", false),
        (PackageKind::Skill, "skill", false),
    ];
    for (kind, spelling, launchable) in kinds {
        assert_eq!(kind.as_str(), spelling);
        assert_eq!(kind.to_string(), spelling);
        assert_eq!(kind.is_launchable(), launchable);
    }
    let spellings: Vec<&str> = kinds.iter().map(|(kind, _, _)| kind.as_str()).collect();
    assert_eq!(spellings, ["app", "plugin", "skill"]);
    for forbidden in ["bundle", "chat", "agent", "persona", "subagent"] {
        assert!(
            !spellings.contains(&forbidden),
            "manifest kind `{forbidden}` must not exist"
        );
    }
}

#[test]
fn package_identities_versions_and_entry_paths_validate_shape_bounds() {
    let valid_ids = [
        "purrworks.research",
        "freya.instance.1",
        "lua.dropped-runtime",
        "app",
    ];
    for value in valid_ids {
        let id = package_id(value);
        assert_eq!(id.as_str(), value);
        assert_eq!(id.to_string(), value);
        assert_eq!(id.clone(), package_id(value));
    }
    let max_id = "a".repeat(PackageId::MAX_BYTES);
    assert_eq!(package_id(&max_id).as_str().len(), PackageId::MAX_BYTES);
    let overlong_id = "a".repeat(PackageId::MAX_BYTES + 1);
    let invalid_ids = [
        String::new(),
        "Purrworks.Research".to_owned(),
        "purr/works".to_owned(),
        ".leading".to_owned(),
        "trailing.".to_owned(),
        "empty..segment".to_owned(),
        "-edge".to_owned(),
        "edge-".to_owned(),
        "has space".to_owned(),
        "研究".to_owned(),
        overlong_id,
    ];
    for value in invalid_ids {
        expect_code(PackageId::new(value), "invalid package id");
    }

    for value in ["0.1.0", "1.0.0-alpha.1+build", "v1.0.0"] {
        let version = package_version(value);
        assert_eq!(version.as_str(), value);
        assert_eq!(version.to_string(), value);
        assert_eq!(version.clone(), package_version(value));
    }
    let overlong_version = "v".repeat(PackageVersion::MAX_BYTES + 1);
    for invalid in [
        String::new(),
        "has space".to_owned(),
        "version\t1".to_owned(),
        "版本1".to_owned(),
        overlong_version,
    ] {
        expect_code(PackageVersion::new(invalid), "invalid package version");
    }

    for value in ["host/init.lua", "src/main.lua"] {
        let path = entry_path(value);
        assert_eq!(path.as_str(), value);
        assert_eq!(path.to_string(), value);
        assert_eq!(path.clone(), entry_path(value));
    }
    let max_path = "a".repeat(EntryPath::MAX_BYTES);
    assert_eq!(entry_path(&max_path).as_str().len(), EntryPath::MAX_BYTES);
    let overlong_path = "a".repeat(EntryPath::MAX_BYTES + 1);
    for invalid in [
        String::new(),
        "   ".to_owned(),
        "host\0init.lua".to_owned(),
        "host/line\nbreak.lua".to_owned(),
        overlong_path,
    ] {
        expect_code(EntryPath::new(invalid), "invalid entry path");
    }
}

#[test]
fn service_names_and_setting_keys_use_bounded_identifiers() {
    for value in ["llm", "search", "storage.v1", "telemetry-export"] {
        let name = service(value);
        assert_eq!(name.as_str(), value);
        assert_eq!(name.to_string(), value);
        assert_eq!(name.clone(), service(value));
    }
    let long_service = "s".repeat(ServiceName::MAX_BYTES + 1);
    for invalid in [
        String::new(),
        "LLM".to_owned(),
        "svc/name".to_owned(),
        "svc..name".to_owned(),
        "-svc".to_owned(),
        long_service,
    ] {
        expect_code(ServiceName::new(invalid), "invalid service name");
    }

    for value in ["api.endpoint", "result.limit", "flags"] {
        let key = setting_key(value);
        assert_eq!(key.as_str(), value);
        assert_eq!(key.to_string(), value);
        assert_eq!(key.clone(), setting_key(value));
    }
    let long_key = "k".repeat(SettingKey::MAX_BYTES + 1);
    for invalid in [
        String::new(),
        "API.Endpoint".to_owned(),
        "key/name".to_owned(),
        "key with space".to_owned(),
        long_key,
    ] {
        expect_code(SettingKey::new(invalid), "invalid setting key");
    }
}

#[test]
fn manifest_defaults_and_builders_preserve_declarations_and_stable_order() {
    let id = package_id("purrworks.research");
    let version = package_version("0.1.0");
    let entry = entry_path("host/init.lua");
    let base = PackageManifest::new(id.clone(), PackageKind::App, version.clone(), entry.clone());

    assert_eq!(base.version(), ManifestVersion::CURRENT);
    assert_eq!(base.id(), &id);
    assert_eq!(base.kind(), PackageKind::App);
    assert_eq!(base.package_version(), &version);
    assert_eq!(base.api_version(), HostApiVersion::CURRENT);
    assert_eq!(base.engine(), PackageEngine::CURRENT);
    assert_eq!(base.entry(), &entry);
    assert!(base.ui().is_none());
    assert_eq!(base.provides(), []);
    assert_eq!(base.requires(), []);
    assert_eq!(base.optional_requires(), []);
    assert!(base.capabilities().is_empty());
    assert_eq!(base.execution().instances(), InstancePolicy::Single);
    assert!(!base.execution().background_allowed());
    assert!(base.metadata().is_empty());
    assert!(base.declarations().is_empty());
    assert!(base.config().is_empty());
    assert_eq!(base.clone(), base);

    let ui = PackageUiDeclaration::new(
        UiProtocolVersion::CURRENT,
        [UiSlot::Status, UiSlot::Main, UiSlot::Main],
    );
    assert_eq!(ui.protocol_version(), UiProtocolVersion::V1);
    assert_eq!(ui.slots(), [UiSlot::Main, UiSlot::Status]);
    assert!(ui.declares_slot(UiSlot::Main));
    assert!(ui.declares_slot(UiSlot::Status));
    assert!(!ui.declares_slot(UiSlot::Sidebar));

    let declarations = expect_ok(
        PackageDeclarations::new(
            [
                symbol("research.zeta", None),
                symbol("research.alpha", None),
            ],
            [symbol("research.done", None)],
            [symbol("normalize", Some("Normalize a result"))],
        ),
        "valid package declarations",
    );
    assert_eq!(
        declarations
            .commands()
            .iter()
            .map(DeclaredSymbol::name)
            .collect::<Vec<_>>(),
        ["research.alpha", "research.zeta"]
    );
    assert_eq!(declarations.events()[0].name(), "research.done");
    assert_eq!(
        declarations.services()[0].description(),
        Some("Normalize a result")
    );

    let config = expect_ok(
        ConfigSchema::new([
            expect_ok(
                SettingDeclaration::new(
                    setting_key("result.limit"),
                    SettingKind::Integer,
                    false,
                    None,
                ),
                "valid setting declaration",
            ),
            expect_ok(
                SettingDeclaration::new(
                    setting_key("network.endpoint"),
                    SettingKind::String,
                    true,
                    Some("Endpoint to query"),
                ),
                "valid setting declaration",
            ),
        ]),
        "valid config schema",
    );
    assert_eq!(
        config
            .settings()
            .iter()
            .map(|setting| setting.key().as_str())
            .collect::<Vec<_>>(),
        ["network.endpoint", "result.limit"]
    );
    let endpoint = config
        .get(&setting_key("network.endpoint"))
        .map(|setting| (setting.kind(), setting.is_required()));
    assert_eq!(endpoint, Some((SettingKind::String, true)));
    assert!(config.get(&setting_key("missing")).is_none());

    let network = expect_ok(NetworkHost::new("api.example.com"), "valid network host");
    let capabilities = CapabilityDeclaration::new([
        CapabilityRequest::Storage(StorageScope::App),
        CapabilityRequest::Network(network),
        CapabilityRequest::Model,
    ]);
    let metadata = expect_ok(
        PackageMetadata::new(Some("Research"), Some("Local research workspace")),
        "valid metadata",
    );
    let execution = ExecutionPolicy::new(InstancePolicy::Multiple, true);
    let manifest = base
        .clone()
        .with_ui(ui.clone())
        .provide(service("storage"))
        .provide(service("search"))
        .provide(service("storage"))
        .require(service("llm"))
        .require(service("search"))
        .optional_require(service("telemetry"))
        .with_capabilities(capabilities.clone())
        .with_execution(execution)
        .with_metadata(metadata.clone())
        .with_declarations(declarations.clone())
        .with_config(config.clone());

    assert_eq!(manifest.ui(), Some(&ui));
    assert_eq!(
        manifest
            .provides()
            .iter()
            .map(ServiceName::as_str)
            .collect::<Vec<_>>(),
        ["search", "storage"]
    );
    assert_eq!(
        manifest
            .requires()
            .iter()
            .map(ServiceName::as_str)
            .collect::<Vec<_>>(),
        ["llm", "search"]
    );
    assert_eq!(
        manifest
            .optional_requires()
            .iter()
            .map(ServiceName::as_str)
            .collect::<Vec<_>>(),
        ["telemetry"]
    );
    assert_eq!(manifest.capabilities(), &capabilities);
    assert_eq!(
        manifest.capabilities().requests(),
        [
            CapabilityRequest::Storage(StorageScope::App),
            CapabilityRequest::Network(expect_ok(
                NetworkHost::new("api.example.com"),
                "valid network host"
            )),
            CapabilityRequest::Model,
        ]
    );
    assert_eq!(manifest.execution(), &execution);
    assert_eq!(manifest.metadata(), &metadata);
    assert_eq!(manifest.declarations(), &declarations);
    assert_eq!(manifest.config(), &config);
    assert_eq!(manifest.clone(), manifest);
    assert_ne!(manifest, base);
}

#[test]
fn package_kinds_distinguish_launchable_apps_from_plugins_and_skills() {
    let id = package_id("purrworks.sample");
    let version = package_version("1.0.0");
    let entry = entry_path("host/init.lua");
    let app = PackageManifest::new(id.clone(), PackageKind::App, version.clone(), entry.clone());
    let plugin = PackageManifest::new(
        id.clone(),
        PackageKind::Plugin,
        version.clone(),
        entry.clone(),
    );
    let skill = PackageManifest::new(id, PackageKind::Skill, version, entry);

    assert!(app.kind().is_launchable());
    assert!(!plugin.kind().is_launchable());
    assert!(!skill.kind().is_launchable());
    assert_ne!(app, plugin);
    assert_ne!(plugin, skill);
    assert_ne!(app, skill);

    assert_eq!(InstancePolicy::Single.as_str(), "single");
    assert_eq!(InstancePolicy::Single.to_string(), "single");
    assert_eq!(InstancePolicy::Multiple.as_str(), "multiple");
    assert_eq!(InstancePolicy::Multiple.to_string(), "multiple");
    assert_eq!(
        ExecutionPolicy::default().instances(),
        InstancePolicy::Single
    );
    assert!(!ExecutionPolicy::default().background_allowed());
    assert_eq!(
        ExecutionPolicy::new(InstancePolicy::Multiple, true).instances(),
        InstancePolicy::Multiple
    );
    assert!(ExecutionPolicy::new(InstancePolicy::Multiple, true).background_allowed());
}

#[test]
fn metadata_and_declared_symbols_validate_bounds_and_unique_names() {
    let max_title = "t".repeat(PackageMetadata::MAX_TITLE_BYTES);
    let max_description = "d".repeat(PackageMetadata::MAX_DESCRIPTION_BYTES);
    let metadata = expect_ok(
        PackageMetadata::new(Some(&max_title), Some(&max_description)),
        "metadata at bounds",
    );
    assert_eq!(metadata.title(), Some(max_title.as_str()));
    assert_eq!(metadata.description(), Some(max_description.as_str()));
    assert!(!metadata.is_empty());
    assert!(PackageMetadata::empty().is_empty());
    assert!(expect_ok(PackageMetadata::new(None, None), "empty metadata").is_empty());

    let overlong_title = "t".repeat(PackageMetadata::MAX_TITLE_BYTES + 1);
    let overlong_description = "d".repeat(PackageMetadata::MAX_DESCRIPTION_BYTES + 1);
    for (title, description) in [
        (Some(""), None),
        (Some("   "), None),
        (None, Some("")),
        (Some("bad\nline"), None),
        (None, Some("bad\tdescription")),
        (Some(overlong_title.as_str()), None),
        (None, Some(overlong_description.as_str())),
    ] {
        expect_code(
            PackageMetadata::new(title, description),
            "invalid package metadata",
        );
    }

    let max_name = "n".repeat(DeclaredSymbol::MAX_NAME_BYTES);
    let max_symbol_description = "d".repeat(DeclaredSymbol::MAX_DESCRIPTION_BYTES);
    let declared = expect_ok(
        DeclaredSymbol::new(max_name.clone(), Some(&max_symbol_description)),
        "declared symbol at bounds",
    );
    assert_eq!(declared.name(), max_name);
    assert_eq!(
        declared.description(),
        Some(max_symbol_description.as_str())
    );

    let overlong_name = "n".repeat(DeclaredSymbol::MAX_NAME_BYTES + 1);
    let overlong_symbol_description = "d".repeat(DeclaredSymbol::MAX_DESCRIPTION_BYTES + 1);
    for name in [
        String::new(),
        "Upper.Name".to_owned(),
        "bad/name".to_owned(),
        overlong_name,
    ] {
        expect_code(
            DeclaredSymbol::new(name, None),
            "invalid declared symbol name",
        );
    }
    for description in [
        Some(""),
        Some("bad\nline"),
        Some(overlong_symbol_description.as_str()),
    ] {
        expect_code(
            DeclaredSymbol::new("valid.name", description),
            "invalid declared symbol description",
        );
    }

    expect_code(
        PackageDeclarations::new(
            [symbol("dup", None), symbol("dup", Some("other"))],
            Vec::new(),
            Vec::new(),
        ),
        "duplicate command declaration",
    );
    expect_code(
        PackageDeclarations::new(
            Vec::new(),
            [symbol("dup", None), symbol("dup", None)],
            Vec::new(),
        ),
        "duplicate event declaration",
    );
    expect_code(
        PackageDeclarations::new(
            Vec::new(),
            Vec::new(),
            [symbol("dup", None), symbol("dup", None)],
        ),
        "duplicate service declaration",
    );
    assert!(PackageDeclarations::empty().is_empty());
    assert!(PackageDeclarations::default().is_empty());
}

#[test]
fn config_schema_uses_closed_value_kinds_and_rejects_duplicate_keys() {
    let kinds = [
        (SettingKind::Bool, "bool"),
        (SettingKind::Integer, "integer"),
        (SettingKind::Float, "float"),
        (SettingKind::String, "string"),
        (SettingKind::Array, "array"),
        (SettingKind::Map, "map"),
    ];
    for (kind, spelling) in kinds {
        assert_eq!(kind.as_str(), spelling);
        assert_eq!(kind.to_string(), spelling);
    }

    let overlong_description = "d".repeat(SettingDeclaration::MAX_DESCRIPTION_BYTES + 1);
    for description in [
        Some(""),
        Some("bad\nsetting"),
        Some(overlong_description.as_str()),
    ] {
        expect_code(
            SettingDeclaration::new(
                setting_key("limit"),
                SettingKind::Integer,
                true,
                description,
            ),
            "invalid setting description",
        );
    }

    let declaration = expect_ok(
        SettingDeclaration::new(
            setting_key("flags"),
            SettingKind::Array,
            true,
            Some("Enabled flags"),
        ),
        "valid setting declaration",
    );
    assert_eq!(declaration.key(), &setting_key("flags"));
    assert_eq!(declaration.kind(), SettingKind::Array);
    assert!(declaration.is_required());
    assert_eq!(declaration.description(), Some("Enabled flags"));

    expect_code(
        ConfigSchema::new([
            expect_ok(
                SettingDeclaration::new(setting_key("same.key"), SettingKind::Bool, false, None),
                "first setting declaration",
            ),
            expect_ok(
                SettingDeclaration::new(setting_key("same.key"), SettingKind::String, true, None),
                "second setting declaration",
            ),
        ]),
        "duplicate config setting key",
    );
    assert!(ConfigSchema::empty().is_empty());
    assert!(ConfigSchema::default().is_empty());
}

#[test]
fn manifest_validation_rejects_builder_constructed_policy_conflicts() {
    let id = package_id("purrworks.sample");
    let version = package_version("1.0.0");
    let entry = entry_path("host/init.lua");
    let base =
        |kind: PackageKind| PackageManifest::new(id.clone(), kind, version.clone(), entry.clone());

    expect_ok(base(PackageKind::App).validate(), "minimal app manifest");
    expect_ok(
        base(PackageKind::Plugin)
            .with_execution(ExecutionPolicy::new(InstancePolicy::Single, true))
            .validate(),
        "plugin background policy",
    );
    expect_ok(
        base(PackageKind::App)
            .provide(service("storage"))
            .require(service("storage"))
            .validate(),
        "a provided service name may also be injected",
    );
    expect_ok(
        base(PackageKind::App)
            .with_execution(ExecutionPolicy::new(InstancePolicy::Multiple, true))
            .validate(),
        "app multiple instances",
    );
    expect_ok(
        base(PackageKind::Skill)
            .with_ui(PackageUiDeclaration::new(
                UiProtocolVersion::CURRENT,
                [UiSlot::Sidebar],
            ))
            .validate(),
        "skill non-main slot",
    );

    for kind in [PackageKind::Plugin, PackageKind::Skill] {
        let error = expect_err(
            base(kind)
                .with_ui(PackageUiDeclaration::new(
                    UiProtocolVersion::CURRENT,
                    [UiSlot::Main],
                ))
                .validate(),
            "non-app main slot",
        );
        assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
        assert!(error.message().contains("main"), "{}", error.message());
    }

    let error = expect_err(
        base(PackageKind::Plugin)
            .with_execution(ExecutionPolicy::new(InstancePolicy::Multiple, false))
            .validate(),
        "plugin multiple instances",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
    assert!(
        error.message().contains("multiple instances"),
        "{}",
        error.message()
    );

    let error = expect_err(
        base(PackageKind::App)
            .require(service("search"))
            .optional_require(service("search"))
            .validate(),
        "conflicting service declarations",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
    assert!(error.message().contains("both"), "{}", error.message());

    for escaping in ["../escape.lua", "/absolute.lua", "host/../escape.lua"] {
        let manifest = PackageManifest::new(
            id.clone(),
            PackageKind::App,
            version.clone(),
            entry_path(escaping),
        );
        let error = expect_err(manifest.validate(), "builder entry path escape");
        assert_eq!(error.code(), RuntimeErrorCode::ManifestPathEscape);
        assert!(!error.message().is_empty());
    }
}

#[test]
fn manifest_value_nesting_is_bounded_with_source_positions() {
    use super::syntax::{parse_document, MAX_VALUE_NESTING};

    let array_at_limit = format!(
        "key = {}1{}\n",
        "[".repeat(MAX_VALUE_NESTING),
        "]".repeat(MAX_VALUE_NESTING)
    );
    expect_ok(parse_document(&array_at_limit), "array at nesting limit");
    let array_over_limit = format!(
        "key = {}1{}\n",
        "[".repeat(MAX_VALUE_NESTING + 1),
        "]".repeat(MAX_VALUE_NESTING + 1)
    );
    let error = expect_err(
        parse_document(&array_over_limit),
        "array over nesting limit",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
    assert!(
        error.message().contains("nesting"),
        "the nesting reason was lost: {}",
        error.message()
    );
    assert!(
        error.message().contains("line 1, column"),
        "the nesting diagnostic must carry a position: {}",
        error.message()
    );

    let inline_at_limit = format!(
        "key = {}1{}\n",
        "{ value = ".repeat(MAX_VALUE_NESTING),
        "}".repeat(MAX_VALUE_NESTING)
    );
    expect_ok(
        parse_document(&inline_at_limit),
        "inline table at nesting limit",
    );
    let inline_over_limit = format!(
        "key = {}1{}\n",
        "{ value = ".repeat(MAX_VALUE_NESTING + 1),
        "}".repeat(MAX_VALUE_NESTING + 1)
    );
    let error = expect_err(
        parse_document(&inline_over_limit),
        "inline table over nesting limit",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
    assert!(error.message().contains("nesting"), "{}", error.message());
    assert!(
        error.message().contains("line 1, column"),
        "{}",
        error.message()
    );

    let huge = format!("key = {}\n", "[".repeat(60_000));
    let error = expect_err(parse_document(&huge), "very deep array");
    assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
    assert!(error.message().contains("nesting"), "{}", error.message());
}

#[test]
fn manifest_schema_source_defines_no_chat_or_agent_specific_fields() {
    let sources = [
        ("mod.rs", include_str!("mod.rs")),
        ("protocol.rs", include_str!("protocol.rs")),
        ("identity.rs", include_str!("identity.rs")),
        ("declaration.rs", include_str!("declaration.rs")),
        ("package.rs", include_str!("package.rs")),
        ("parse.rs", include_str!("parse.rs")),
        ("path.rs", include_str!("path.rs")),
        ("syntax.rs", include_str!("syntax.rs")),
    ];
    let mut code = String::new();
    for (name, source) in sources {
        assert!(!source.is_empty(), "{name} must not be empty");
        for line in source.lines() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            code.push_str(line);
            code.push('\n');
        }
    }
    assert!(
        code.contains("pub struct PackageManifest"),
        "the scan must inspect real manifest code"
    );
    assert!(
        code.contains("pub fn parse_str"),
        "the scan must inspect the manifest parser"
    );
    assert!(
        code.len() > 1024,
        "the scan must inspect non-trivial manifest source"
    );
    let lowercase = code.to_ascii_lowercase();
    for forbidden in ["chat", "agent", "persona", "subagent", "conversation"] {
        assert!(
            !lowercase.contains(forbidden),
            "manifest schema code must not contain `{forbidden}`"
        );
    }
}
