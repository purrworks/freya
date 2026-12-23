//! Contract tests for the `manifest/v1` and `profile/v1` schema DTOs.
//!
//! These tests drive the public crate-root API. They assert the stable schema
//! spellings, closed package kind distinctions, capability declarations as
//! requests only, the shared setting key seam between a package manifest
//! config schema and a host profile app settings block, bounded identifier and
//! value validation, and that both schemas stay generic platform contracts.

use std::fmt;

use freya_runtime::{
    CapabilityDeclaration, CapabilityRequest, ConfigSchema, DeclaredSymbol, EntryPath,
    ExecutionPolicy, HostApiVersion, HostValue, InstancePolicy, ManifestVersion, ModelId,
    ModelSelection, NetworkHost, PackageDeclarations, PackageEngine, PackageId, PackageKind,
    PackageManifest, PackageMetadata, PackageUiDeclaration, PackageVersion, Profile,
    ProfileAppSettings, ProfileId, ProfileName, ProfileVersion, ProviderId, RuntimeError,
    RuntimeErrorCode, ServiceName, SettingDeclaration, SettingKey, SettingKind, StorageScope,
    UiProtocolVersion, UiSlot,
};

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_code<T>(result: Result<T, RuntimeError>, code: RuntimeErrorCode, context: &str) {
    let error = match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    };
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(!error.message().is_empty(), "{context}: empty message");
}

fn package_id(value: &str) -> PackageId {
    expect_ok(PackageId::new(value), "valid package id")
}

fn setting_key(value: &str) -> SettingKey {
    expect_ok(SettingKey::new(value), "valid setting key")
}

#[test]
fn manifest_v1_contract_declares_generic_package_metadata_services_and_requests() {
    assert_eq!(ManifestVersion::CURRENT.as_str(), "manifest/v1");
    assert_eq!(HostApiVersion::CURRENT.as_str(), "1");
    assert_eq!(PackageEngine::CURRENT.as_str(), "lua5.4");

    let app_id = package_id("purrworks.research");
    let setting_key = setting_key("provider.limit");
    let config = expect_ok(
        ConfigSchema::new([expect_ok(
            SettingDeclaration::new(
                setting_key.clone(),
                SettingKind::Integer,
                true,
                Some("Maximum result count"),
            ),
            "valid setting declaration",
        )]),
        "valid config schema",
    );
    let declarations = expect_ok(
        PackageDeclarations::new(
            vec![expect_ok(
                DeclaredSymbol::new("research.run", Some("Run a query")),
                "valid command declaration",
            )],
            Vec::new(),
            Vec::new(),
        ),
        "valid package declarations",
    );
    let requests = CapabilityDeclaration::new([
        CapabilityRequest::Storage(StorageScope::App),
        CapabilityRequest::Network(expect_ok(
            NetworkHost::new("api.example.com"),
            "valid network host",
        )),
        CapabilityRequest::Model,
    ]);
    let metadata = expect_ok(
        PackageMetadata::new(Some("Research"), Some("Generic research workspace")),
        "valid package metadata",
    );
    let manifest = PackageManifest::new(
        app_id.clone(),
        PackageKind::App,
        expect_ok(PackageVersion::new("0.1.0"), "valid package version"),
        expect_ok(EntryPath::new("host/init.lua"), "valid entry path"),
    )
    .with_ui(PackageUiDeclaration::new(
        UiProtocolVersion::CURRENT,
        [UiSlot::Main, UiSlot::Sidebar],
    ))
    .provide(expect_ok(ServiceName::new("storage"), "valid service name"))
    .require(expect_ok(ServiceName::new("llm"), "valid service name"))
    .optional_require(expect_ok(
        ServiceName::new("telemetry"),
        "valid service name",
    ))
    .with_capabilities(requests.clone())
    .with_execution(ExecutionPolicy::new(InstancePolicy::Single, false))
    .with_metadata(metadata)
    .with_declarations(declarations)
    .with_config(config.clone());

    assert_eq!(manifest.version(), ManifestVersion::V1);
    assert_eq!(manifest.api_version(), HostApiVersion::V1);
    assert_eq!(manifest.engine(), PackageEngine::Lua54);
    assert_eq!(manifest.id(), &app_id);
    assert_eq!(manifest.kind(), PackageKind::App);
    assert!(manifest.kind().is_launchable());
    assert_eq!(
        manifest
            .provides()
            .iter()
            .map(ServiceName::as_str)
            .collect::<Vec<_>>(),
        ["storage"]
    );
    assert_eq!(
        manifest
            .requires()
            .iter()
            .map(ServiceName::as_str)
            .collect::<Vec<_>>(),
        ["llm"]
    );
    assert_eq!(
        manifest
            .optional_requires()
            .iter()
            .map(ServiceName::as_str)
            .collect::<Vec<_>>(),
        ["telemetry"]
    );
    assert_eq!(manifest.capabilities(), &requests);
    assert_eq!(
        manifest.capabilities().requests(),
        [
            CapabilityRequest::Storage(StorageScope::App),
            CapabilityRequest::Network(expect_ok(
                NetworkHost::new("api.example.com"),
                "valid network host"
            )),
            CapabilityRequest::Model,
        ],
        "capability declarations carry requests only"
    );
    assert_eq!(manifest.config(), &config);
    assert_eq!(
        manifest
            .config()
            .get(&setting_key)
            .map(SettingDeclaration::kind),
        Some(SettingKind::Integer)
    );
    let ui = match manifest.ui() {
        Some(ui) => ui,
        None => panic!("manifest must carry the declared UI slots"),
    };
    assert_eq!(ui.protocol_version(), UiProtocolVersion::V1);
    assert_eq!(ui.slots(), [UiSlot::Main, UiSlot::Sidebar]);

    let plugin = PackageManifest::new(
        app_id.clone(),
        PackageKind::Plugin,
        expect_ok(PackageVersion::new("0.1.0"), "valid package version"),
        expect_ok(EntryPath::new("host/init.lua"), "valid entry path"),
    );
    let skill = PackageManifest::new(
        app_id,
        PackageKind::Skill,
        expect_ok(PackageVersion::new("0.1.0"), "valid package version"),
        expect_ok(EntryPath::new("host/init.lua"), "valid entry path"),
    );
    assert!(!plugin.kind().is_launchable());
    assert!(!skill.kind().is_launchable());
    assert_ne!(manifest, plugin);
    assert_ne!(plugin, skill);
}

#[test]
fn profile_v1_contract_references_model_and_bounds_host_owned_app_settings() {
    assert_eq!(ProfileVersion::CURRENT.as_str(), "profile/v1");

    let app_id = package_id("purrworks.research");
    let setting_key = setting_key("provider.limit");
    let settings = expect_ok(
        ProfileAppSettings::new(
            app_id.clone(),
            [(setting_key.clone(), HostValue::Integer(5))],
        ),
        "valid app settings",
    );
    let provider = expect_ok(ProviderId::new("local"), "valid provider id");
    let model = expect_ok(ModelId::new("qwen2.5:7b"), "valid model id");
    let selection = ModelSelection::new(provider.clone(), model);
    let profile = expect_ok(
        Profile::new(
            expect_ok(ProfileId::new("default"), "valid profile id"),
            expect_ok(ProfileName::new("Default"), "valid profile name"),
        )
        .with_model(selection.clone())
        .with_default_app(app_id.clone())
        .with_app_settings(settings.clone()),
        "valid profile app settings",
    );

    assert_eq!(profile.version(), ProfileVersion::V1);
    assert_eq!(profile.id().as_str(), "default");
    assert_eq!(profile.name().as_str(), "Default");
    assert_eq!(profile.model(), Some(&selection));
    assert_eq!(
        profile.model().map(ModelSelection::provider),
        Some(&provider)
    );
    assert_eq!(profile.default_app(), Some(&app_id));
    assert_eq!(profile.app_settings_for(&app_id), Some(&settings));
    assert_eq!(
        profile
            .app_settings_for(&app_id)
            .and_then(|block| block.value(&setting_key)),
        Some(&HostValue::Integer(5))
    );
    assert_eq!(
        profile.app_settings()[0]
            .values()
            .keys()
            .collect::<Vec<_>>(),
        [&setting_key]
    );
}

#[test]
fn manifest_and_profile_reject_invalid_bounds_fail_closed() {
    for invalid in [
        String::new(),
        "Invalid.Upper".to_owned(),
        "path/traversal".to_owned(),
        "empty..segment".to_owned(),
    ] {
        expect_code(
            PackageId::new(invalid.clone()),
            RuntimeErrorCode::InvalidArgument,
            "invalid package id",
        );
        expect_code(
            ProfileId::new(invalid),
            RuntimeErrorCode::InvalidArgument,
            "invalid profile id",
        );
    }
    expect_code(
        EntryPath::new(""),
        RuntimeErrorCode::InvalidArgument,
        "empty entry path",
    );
    expect_code(
        ServiceName::new(""),
        RuntimeErrorCode::InvalidArgument,
        "empty service name",
    );
    expect_code(
        SettingKey::new(""),
        RuntimeErrorCode::InvalidArgument,
        "empty setting key",
    );
    expect_code(
        PackageVersion::new(""),
        RuntimeErrorCode::InvalidArgument,
        "empty package version",
    );
    expect_code(
        PackageMetadata::new(Some(""), None),
        RuntimeErrorCode::InvalidArgument,
        "empty package title",
    );
    expect_code(
        ModelId::new(""),
        RuntimeErrorCode::InvalidArgument,
        "empty model id",
    );
    expect_code(
        ProviderId::new(""),
        RuntimeErrorCode::InvalidArgument,
        "empty provider id",
    );
    expect_code(
        ProfileName::new("   "),
        RuntimeErrorCode::InvalidArgument,
        "whitespace profile name",
    );

    let app_id = package_id("purrworks.research");
    let key = setting_key("limit");
    expect_code(
        ProfileAppSettings::new(
            app_id.clone(),
            [
                (key.clone(), HostValue::Integer(1)),
                (key.clone(), HostValue::Integer(2)),
            ],
        ),
        RuntimeErrorCode::InvalidArgument,
        "duplicate setting key",
    );
    expect_code(
        ProfileAppSettings::new(app_id.clone(), [(key, HostValue::Float(f64::INFINITY))]),
        RuntimeErrorCode::InvalidArgument,
        "non-finite setting value",
    );

    let settings = expect_ok(
        ProfileAppSettings::new(app_id, Vec::<(SettingKey, HostValue)>::new()),
        "empty app settings",
    );
    let profile = expect_ok(
        Profile::new(
            expect_ok(ProfileId::new("default"), "valid profile id"),
            expect_ok(ProfileName::new("Default"), "valid profile name"),
        )
        .with_app_settings(settings.clone()),
        "first app settings block",
    );
    expect_code(
        profile.with_app_settings(settings),
        RuntimeErrorCode::InvalidArgument,
        "duplicate app settings block",
    );
}
