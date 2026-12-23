//! Unit tests for the `profile/v1` host profile schema contracts.

use std::collections::BTreeMap;
use std::fmt;

use freya_lua_host::{HostValue, ValueLimits};

use crate::error::RuntimeErrorCode;
use crate::manifest::{ConfigSchema, PackageId, SettingDeclaration, SettingKey, SettingKind};
use crate::profile::{
    AppConfigSchemas, ModelId, ModelSelection, Profile, ProfileAppSettings, ProfileCodec,
    ProfileDefaults, ProfileId, ProfileJsonCodec, ProfileName, ProfileStore, ProfileVersion,
    ProviderId,
};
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

fn expect_profile_error<T>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
    context: &str,
) -> RuntimeError {
    let error = expect_err(result, context);
    assert_eq!(
        error.code(),
        code,
        "{context}: unexpected error code: {error}"
    );
    assert!(!error.message().is_empty(), "{context}: empty message");
    error
}

fn expect_some<T>(value: Option<T>, context: &str) -> T {
    match value {
        Some(value) => value,
        None => panic!("{context}: expected a value"),
    }
}

fn profile_id(value: &str) -> ProfileId {
    expect_ok(ProfileId::new(value), "valid profile id")
}

fn profile_name(value: &str) -> ProfileName {
    expect_ok(ProfileName::new(value), "valid profile name")
}

fn provider_id(value: &str) -> ProviderId {
    expect_ok(ProviderId::new(value), "valid provider id")
}

fn model_id(value: &str) -> ModelId {
    expect_ok(ModelId::new(value), "valid model id")
}

fn app_id(value: &str) -> PackageId {
    expect_ok(PackageId::new(value), "valid app package id")
}

fn setting_key(value: &str) -> SettingKey {
    expect_ok(SettingKey::new(value), "valid setting key")
}

fn config_schema(entries: &[SettingSpec]) -> ConfigSchema {
    let mut declarations = Vec::with_capacity(entries.len());
    for &(key, kind, required) in entries {
        declarations.push(expect_ok(
            SettingDeclaration::new(setting_key(key), kind, required, None),
            "valid setting declaration",
        ));
    }
    expect_ok(ConfigSchema::new(declarations), "valid config schema")
}

type SettingSpec<'a> = (&'a str, SettingKind, bool);
type AppSchemaSpec<'a> = (&'a str, &'a [SettingSpec<'a>]);

fn app_schemas(apps: &[AppSchemaSpec<'_>]) -> AppConfigSchemas {
    let mut schemas = AppConfigSchemas::new();
    for &(app, entries) in apps {
        expect_ok(
            schemas.insert(app_id(app), config_schema(entries)),
            "valid app schema registration",
        );
    }
    schemas
}

fn app_settings(app: &str, entries: &[(&str, HostValue)]) -> ProfileAppSettings {
    let mut values = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        values.push((setting_key(key), value.clone()));
    }
    expect_ok(
        ProfileAppSettings::new(app_id(app), values),
        "valid app settings",
    )
}

#[test]
fn profile_version_uses_the_stable_profile_v1_spelling() {
    assert_eq!(ProfileVersion::V1.as_str(), "profile/v1");
    assert_eq!(ProfileVersion::CURRENT, ProfileVersion::V1);
    assert_eq!(ProfileVersion::CURRENT.to_string(), "profile/v1");
}

#[test]
fn profile_identity_and_provider_references_validate_bounds() {
    let id = profile_id("local.research");
    assert_eq!(id.as_str(), "local.research");
    assert_eq!(id.to_string(), "local.research");
    assert_eq!(id.clone(), profile_id("local.research"));
    let overlong_id = "p".repeat(ProfileId::MAX_BYTES + 1);
    for invalid in [
        String::new(),
        "Default".to_owned(),
        "profile/one".to_owned(),
        "profile..two".to_owned(),
        "-profile".to_owned(),
        "profile name".to_owned(),
        overlong_id,
    ] {
        expect_code(ProfileId::new(invalid), "invalid profile id");
    }

    let name = profile_name("Local Research");
    assert_eq!(name.as_str(), "Local Research");
    assert_eq!(name.to_string(), "Local Research");
    assert_eq!(
        profile_name("研究配置").as_str(),
        "研究配置",
        "display names allow Unicode text"
    );
    let overlong_name = "n".repeat(ProfileName::MAX_BYTES + 1);
    for invalid in [
        String::new(),
        "   ".to_owned(),
        "line\nbreak".to_owned(),
        "tab\tname".to_owned(),
        overlong_name,
    ] {
        expect_code(ProfileName::new(invalid), "invalid profile name");
    }

    let provider = provider_id("local.ollama");
    assert_eq!(provider.as_str(), "local.ollama");
    assert_eq!(provider.to_string(), "local.ollama");
    assert_eq!(provider.clone(), provider_id("local.ollama"));
    let overlong_provider = "v".repeat(ProviderId::MAX_BYTES + 1);
    for invalid in [
        String::new(),
        "Vendor".to_owned(),
        "vendor/provider".to_owned(),
        "vendor provider".to_owned(),
        overlong_provider,
    ] {
        expect_code(ProviderId::new(invalid), "invalid provider id");
    }

    for value in [
        "gpt-4o-mini",
        "qwen2.5:7b",
        "meta-llama/Llama-3.1-8B-Instruct",
    ] {
        let model = model_id(value);
        assert_eq!(model.as_str(), value);
        assert_eq!(model.to_string(), value);
        assert_eq!(model.clone(), model_id(value));
    }
    let overlong_model = "m".repeat(ModelId::MAX_BYTES + 1);
    for invalid in [
        String::new(),
        "model name".to_owned(),
        "model\tname".to_owned(),
        "模型".to_owned(),
        overlong_model,
    ] {
        expect_code(ModelId::new(invalid), "invalid model id");
    }
}

#[test]
fn profile_builders_preserve_identity_model_default_app_and_equality() {
    let id = profile_id("default");
    let name = profile_name("Default Profile");
    let base = Profile::new(id.clone(), name.clone());
    assert_eq!(base.version(), ProfileVersion::CURRENT);
    assert_eq!(base.id(), &id);
    assert_eq!(base.name(), &name);
    assert!(base.model().is_none());
    assert!(base.default_app().is_none());
    assert_eq!(base.app_settings(), []);
    assert_eq!(base.clone(), base);

    let selection = ModelSelection::new(provider_id("local"), model_id("qwen2.5:7b"));
    assert_eq!(selection.provider(), &provider_id("local"));
    assert_eq!(selection.model(), &model_id("qwen2.5:7b"));
    assert_eq!(
        selection.clone(),
        ModelSelection::new(provider_id("local"), model_id("qwen2.5:7b"))
    );
    assert_ne!(
        selection,
        ModelSelection::new(provider_id("local"), model_id("gpt-4o-mini"))
    );

    let app = app_id("purrworks.research");
    let profile = base
        .clone()
        .with_model(selection.clone())
        .with_default_app(app.clone());
    assert_eq!(profile.model(), Some(&selection));
    assert_eq!(profile.default_app(), Some(&app));
    assert_eq!(profile.id(), &id);
    assert_eq!(profile.name(), &name);
    assert_ne!(profile, base);
    assert_eq!(profile.clone(), profile);
}

#[test]
fn profile_app_settings_bind_bounded_host_values_to_one_app() {
    let app = app_id("purrworks.research");
    let endpoint_value = HostValue::String("https://api.example.com".to_owned());
    let mut layout = BTreeMap::new();
    let _previous = layout.insert("columns".to_owned(), HostValue::Integer(2));
    let layout_value = HostValue::Map(layout);

    let settings = expect_ok(
        ProfileAppSettings::new(
            app.clone(),
            [
                (setting_key("window.layout"), layout_value.clone()),
                (setting_key("api.endpoint"), endpoint_value.clone()),
                (
                    setting_key("flags"),
                    HostValue::array([HostValue::Bool(true)]),
                ),
            ],
        ),
        "valid app settings",
    );
    assert_eq!(settings.app_id(), &app);
    assert_eq!(settings.values().len(), 3);
    assert_eq!(
        settings.value(&setting_key("api.endpoint")),
        Some(&endpoint_value)
    );
    assert_eq!(
        settings.value(&setting_key("window.layout")),
        Some(&layout_value)
    );
    assert!(!settings.is_empty());
    assert_eq!(settings.clone(), settings);
    let keys: Vec<&str> = settings.values().keys().map(SettingKey::as_str).collect();
    assert_eq!(keys, ["api.endpoint", "flags", "window.layout"]);

    expect_code(
        ProfileAppSettings::new(
            app.clone(),
            [
                (setting_key("same.key"), HostValue::Integer(1)),
                (setting_key("same.key"), HostValue::Integer(2)),
            ],
        ),
        "duplicate setting key",
    );
    expect_code(
        ProfileAppSettings::new(
            app.clone(),
            [(setting_key("bad.float"), HostValue::Float(f64::NAN))],
        ),
        "non-finite float value",
    );
    expect_code(
        ProfileAppSettings::new(
            app.clone(),
            [(
                setting_key("bad.string"),
                HostValue::String("s".repeat(ValueLimits::default().max_string_bytes + 1)),
            )],
        ),
        "oversized string value",
    );
    expect_code(
        ProfileAppSettings::new(
            app.clone(),
            [(
                setting_key("bad.items"),
                HostValue::array(std::iter::repeat_n(
                    HostValue::Null,
                    ValueLimits::default().max_items + 1,
                )),
            )],
        ),
        "oversized array value",
    );
    let mut too_deep = HostValue::Null;
    for _ in 0..=ValueLimits::default().max_depth {
        too_deep = HostValue::Array(vec![too_deep]);
    }
    expect_code(
        ProfileAppSettings::new(app, [(setting_key("bad.depth"), too_deep)]),
        "deeply nested value",
    );
}

#[test]
fn profile_stores_sorted_unique_app_settings_blocks_and_generic_values() {
    let profile_id = profile_id("work");
    let profile_name = profile_name("Work");
    let alpha = app_id("lua.alpha");
    let zeta = app_id("lua.zeta");
    let alpha_settings = expect_ok(
        ProfileAppSettings::new(
            alpha.clone(),
            [(
                setting_key("editor.font"),
                HostValue::String("mono".to_owned()),
            )],
        ),
        "valid alpha settings",
    );
    let zeta_settings = expect_ok(
        ProfileAppSettings::new(
            zeta.clone(),
            [
                (setting_key("layout"), HostValue::String("split".to_owned())),
                (setting_key("retry.limit"), HostValue::Integer(3)),
            ],
        ),
        "valid zeta settings",
    );

    let profile = expect_ok(
        expect_ok(
            Profile::new(profile_id, profile_name).with_app_settings(zeta_settings.clone()),
            "first app settings",
        )
        .with_app_settings(alpha_settings.clone()),
        "second app settings",
    );
    assert_eq!(profile.app_settings().len(), 2);
    assert_eq!(
        profile
            .app_settings()
            .iter()
            .map(ProfileAppSettings::app_id)
            .collect::<Vec<_>>(),
        [&alpha, &zeta]
    );
    assert_eq!(profile.app_settings_for(&alpha), Some(&alpha_settings));
    assert_eq!(profile.app_settings_for(&zeta), Some(&zeta_settings));
    assert!(profile.app_settings_for(&app_id("lua.missing")).is_none());
    assert_eq!(profile.clone(), profile);

    expect_code(
        profile.with_app_settings(alpha_settings),
        "duplicate app settings block",
    );
}

#[test]
fn profile_schema_source_defines_no_chat_or_agent_specific_fields() {
    let sources = [
        ("mod.rs", include_str!("mod.rs")),
        ("protocol.rs", include_str!("protocol.rs")),
        ("identity.rs", include_str!("identity.rs")),
        ("schema.rs", include_str!("schema.rs")),
        ("settings.rs", include_str!("settings.rs")),
        ("store.rs", include_str!("store.rs")),
        ("merge.rs", include_str!("merge.rs")),
        ("codec.rs", include_str!("codec.rs")),
        ("storage.rs", include_str!("storage.rs")),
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
        code.contains("pub struct Profile"),
        "the scan must inspect real profile code"
    );
    assert!(
        code.len() > 1024,
        "the scan must inspect non-trivial profile source"
    );
    let lowercase = code.to_ascii_lowercase();
    for forbidden in ["chat", "agent", "persona", "subagent", "conversation"] {
        assert!(
            !lowercase.contains(forbidden),
            "profile schema code must not contain `{forbidden}`"
        );
    }
}

#[test]
fn model_selection_revalidates_and_exposes_provider_model_text() {
    let selection = ModelSelection::new(
        provider_id("local.ollama"),
        model_id("meta-llama/Llama-3.1-8B-Instruct"),
    );
    expect_ok(selection.validate(), "valid model selection");
    assert_eq!(
        selection.as_provider_model(),
        ("local.ollama", "meta-llama/Llama-3.1-8B-Instruct")
    );
}

#[test]
fn app_config_schemas_reject_duplicate_apps_and_look_up_schemas() {
    let mut schemas = AppConfigSchemas::new();
    assert!(schemas.is_empty());
    expect_ok(
        schemas.insert(
            app_id("lua.alpha"),
            config_schema(&[("limit", SettingKind::Integer, false)]),
        ),
        "register alpha schema",
    );
    assert!(!schemas.is_empty());
    assert!(schemas.schema(&app_id("lua.alpha")).is_some());
    assert!(schemas.schema(&app_id("lua.missing")).is_none());
    expect_profile_error(
        schemas.insert(
            app_id("lua.alpha"),
            config_schema(&[("other", SettingKind::Bool, false)]),
        ),
        RuntimeErrorCode::ProfileInvalid,
        "duplicate app schema",
    );
}

#[test]
fn profile_store_lifecycle_orders_profiles_and_clears_removed_active_selection() {
    let schemas = app_schemas(&[(
        "lua.alpha",
        &[
            ("limit", SettingKind::Integer, false),
            ("label", SettingKind::String, false),
        ],
    )]);
    let mut store = ProfileStore::new();
    assert!(store.active_profile_id().is_none());
    assert!(store.active_profile().is_none());
    assert!(store.list_profiles().is_empty());

    let alpha_id = profile_id("alpha");
    let zeta_id = profile_id("zeta");
    let alpha = expect_ok(
        Profile::new(alpha_id.clone(), profile_name("Alpha")).with_app_settings(app_settings(
            "lua.alpha",
            &[("limit", HostValue::Integer(2))],
        )),
        "valid alpha profile",
    );
    let zeta = Profile::new(zeta_id.clone(), profile_name("Zeta"));

    expect_ok(store.create_profile(zeta.clone(), &schemas), "create zeta");
    expect_ok(
        store.create_profile(alpha.clone(), &schemas),
        "create alpha",
    );
    assert_eq!(store.list_profiles(), vec![&alpha, &zeta]);
    assert_eq!(expect_ok(store.profile(&alpha_id), "get alpha"), &alpha);
    expect_profile_error(
        store.create_profile(alpha.clone(), &schemas),
        RuntimeErrorCode::ProfileInvalid,
        "duplicate profile id",
    );
    expect_profile_error(
        store.profile(&profile_id("missing")),
        RuntimeErrorCode::ProfileNotFound,
        "missing profile lookup",
    );
    expect_profile_error(
        store.select_profile(&profile_id("missing")),
        RuntimeErrorCode::ProfileNotFound,
        "select missing profile",
    );
    expect_ok(store.select_profile(&alpha_id), "select alpha");
    assert_eq!(store.active_profile_id(), Some(&alpha_id));
    assert_eq!(store.active_profile(), Some(&alpha));

    let updated = Profile::new(alpha_id.clone(), profile_name("Alpha Updated"));
    expect_ok(
        store.update_profile(updated.clone(), &schemas),
        "update alpha",
    );
    assert_eq!(
        expect_ok(store.profile(&alpha_id), "get updated alpha"),
        &updated
    );
    assert_eq!(store.active_profile(), Some(&updated));
    expect_profile_error(
        store.update_profile(
            Profile::new(profile_id("missing"), profile_name("Missing")),
            &schemas,
        ),
        RuntimeErrorCode::ProfileNotFound,
        "update missing profile",
    );

    let removed = expect_ok(store.remove_profile(&alpha_id), "remove active profile");
    assert_eq!(removed, updated);
    assert!(store.active_profile_id().is_none());
    assert_eq!(store.list_profiles(), vec![&zeta]);
    expect_profile_error(
        store.remove_profile(&alpha_id),
        RuntimeErrorCode::ProfileNotFound,
        "remove missing profile",
    );

    expect_ok(store.select_profile(&zeta_id), "select zeta");
    store.clear_active_profile();
    assert!(store.active_profile_id().is_none());
}

#[test]
fn profile_store_app_settings_validate_bounds_known_schema_and_unknown_apps() {
    let schemas = app_schemas(&[(
        "lua.alpha",
        &[
            ("limit", SettingKind::Integer, true),
            ("label", SettingKind::String, false),
            ("flags", SettingKind::Array, false),
        ],
    )]);
    let alpha = app_id("lua.alpha");
    let unknown = app_id("lua.unknown");
    let default_id = profile_id("default");
    let mut store = ProfileStore::new();
    expect_ok(
        store.create_profile(
            Profile::new(default_id.clone(), profile_name("Default")),
            &schemas,
        ),
        "create profile",
    );

    expect_ok(
        store.set_app_setting(
            &default_id,
            &alpha,
            setting_key("limit"),
            HostValue::Integer(4),
            &schemas,
        ),
        "set required integer",
    );
    expect_ok(
        store.set_app_setting(
            &default_id,
            &alpha,
            setting_key("label"),
            HostValue::String("ok".to_owned()),
            &schemas,
        ),
        "set string",
    );
    let stored = expect_some(
        expect_ok(
            store.app_settings(&default_id, &alpha),
            "read alpha settings",
        ),
        "alpha settings block",
    )
    .clone();
    assert_eq!(
        stored.value(&setting_key("limit")),
        Some(&HostValue::Integer(4))
    );
    assert_eq!(
        stored.value(&setting_key("label")),
        Some(&HostValue::String("ok".to_owned()))
    );

    let wrong_kind = app_settings(
        "lua.alpha",
        &[("limit", HostValue::String("four".to_owned()))],
    );
    expect_profile_error(
        store.update_app_settings(&default_id, wrong_kind, &schemas),
        RuntimeErrorCode::ProfileInvalid,
        "wrong value kind",
    );
    let foreign_key = app_settings(
        "lua.alpha",
        &[
            ("limit", HostValue::Integer(4)),
            ("foreign.key", HostValue::Bool(true)),
        ],
    );
    let error = expect_profile_error(
        store.update_app_settings(&default_id, foreign_key, &schemas),
        RuntimeErrorCode::ProfileInvalid,
        "foreign setting key",
    );
    assert!(
        error.message().contains("does not declare setting"),
        "{}",
        error.message()
    );
    expect_profile_error(
        store.set_app_setting(
            &default_id,
            &alpha,
            setting_key("foreign.key"),
            HostValue::Bool(true),
            &schemas,
        ),
        RuntimeErrorCode::ProfileInvalid,
        "foreign set setting key",
    );
    expect_profile_error(
        store.set_app_setting(
            &default_id,
            &alpha,
            setting_key("limit"),
            HostValue::String("four".to_owned()),
            &schemas,
        ),
        RuntimeErrorCode::ProfileInvalid,
        "wrong set value kind",
    );
    let oversized = HostValue::String("s".repeat(ValueLimits::default().max_string_bytes + 1));
    expect_profile_error(
        store.set_app_setting(
            &default_id,
            &alpha,
            setting_key("label"),
            oversized,
            &schemas,
        ),
        RuntimeErrorCode::ProfileInvalid,
        "oversized setting value",
    );
    let unchanged = expect_some(
        expect_ok(
            store.app_settings(&default_id, &alpha),
            "read alpha settings",
        ),
        "alpha settings after failures",
    )
    .clone();
    assert_eq!(
        unchanged, stored,
        "rejected updates must not mutate the block"
    );

    let unknown_block = app_settings("lua.unknown", &[("thing", HostValue::Integer(1))]);
    expect_profile_error(
        store.update_app_settings(&default_id, unknown_block.clone(), &schemas),
        RuntimeErrorCode::ProfileInvalid,
        "update unknown app settings",
    );
    expect_profile_error(
        store.set_app_setting(
            &default_id,
            &unknown,
            setting_key("thing"),
            HostValue::Integer(2),
            &schemas,
        ),
        RuntimeErrorCode::ProfileInvalid,
        "set unknown app setting",
    );
    let missing_id = profile_id("missing");
    expect_profile_error(
        store.set_app_setting(
            &missing_id,
            &alpha,
            setting_key("limit"),
            HostValue::Integer(5),
            &schemas,
        ),
        RuntimeErrorCode::ProfileNotFound,
        "set setting on missing profile",
    );

    let replacement = app_settings(
        "lua.alpha",
        &[
            ("limit", HostValue::Integer(9)),
            ("flags", HostValue::array([HostValue::Bool(true)])),
        ],
    );
    expect_ok(
        store.update_app_settings(&default_id, replacement, &schemas),
        "replace settings",
    );
    let replaced = expect_some(
        expect_ok(
            store.app_settings(&default_id, &alpha),
            "read replaced settings",
        ),
        "replaced alpha block",
    )
    .clone();
    assert!(replaced.value(&setting_key("label")).is_none());
    assert_eq!(
        replaced.value(&setting_key("flags")),
        Some(&HostValue::Array(vec![HostValue::Bool(true)]))
    );

    let generic_id = profile_id("generic");
    let generic = expect_ok(
        Profile::new(generic_id.clone(), profile_name("Generic")).with_app_settings(unknown_block),
        "generic profile with unknown app block",
    );
    expect_ok(
        store.create_profile(generic.clone(), &schemas),
        "create generic profile",
    );
    expect_ok(store.validate(&schemas), "validate generic block");
    assert_eq!(
        expect_ok(
            store.app_settings(&generic_id, &unknown),
            "read unknown app"
        ),
        generic.app_settings_for(&unknown)
    );
    assert!(expect_ok(
        store.app_settings(&default_id, &unknown),
        "missing app block"
    )
    .is_none());
}

#[test]
fn profile_resolution_merges_defaults_and_selected_profile_deterministically() {
    let schemas = app_schemas(&[
        (
            "lua.alpha",
            &[
                ("limit", SettingKind::Integer, true),
                ("label", SettingKind::String, false),
                ("flag", SettingKind::Bool, false),
            ],
        ),
        ("lua.zeta", &[("mode", SettingKind::String, false)]),
    ]);
    let alpha = app_id("lua.alpha");
    let zeta = app_id("lua.zeta");
    let default_model = ModelSelection::new(provider_id("local"), model_id("model-default"));
    let profile_model = ModelSelection::new(provider_id("vendor"), model_id("model-profile"));
    let defaults = expect_ok(
        expect_ok(
            ProfileDefaults::new()
                .with_model(default_model.clone())
                .with_default_app(alpha.clone())
                .with_app_settings(app_settings(
                    "lua.alpha",
                    &[
                        ("limit", HostValue::Integer(1)),
                        ("label", HostValue::String("default".to_owned())),
                    ],
                )),
            "default alpha settings",
        )
        .with_app_settings(app_settings(
            "lua.zeta",
            &[("mode", HostValue::String("default".to_owned()))],
        )),
        "default zeta settings",
    );
    let mut store = ProfileStore::new();
    let work_id = profile_id("work");
    let work = expect_ok(
        Profile::new(work_id.clone(), profile_name("Work"))
            .with_model(profile_model.clone())
            .with_default_app(zeta.clone())
            .with_app_settings(app_settings(
                "lua.alpha",
                &[
                    ("limit", HostValue::Integer(7)),
                    ("flag", HostValue::Bool(true)),
                ],
            )),
        "work profile",
    );
    let inherit_id = profile_id("inherit");
    let inherit = Profile::new(inherit_id.clone(), profile_name("Inherit"));
    expect_ok(store.create_profile(work, &schemas), "create work");
    expect_ok(store.create_profile(inherit, &schemas), "create inherit");

    let defaults_only = expect_ok(
        store.resolve_active(&defaults, &schemas),
        "resolve defaults alone",
    );
    assert!(defaults_only.profile_id().is_none());
    assert_eq!(defaults_only.model(), Some(&default_model));
    assert_eq!(defaults_only.default_app(), Some(&alpha));
    assert_eq!(
        defaults_only.setting(&alpha, &setting_key("limit")),
        Some(&HostValue::Integer(1))
    );
    assert_eq!(
        defaults_only.setting(&alpha, &setting_key("label")),
        Some(&HostValue::String("default".to_owned()))
    );
    assert_eq!(
        defaults_only.setting(&zeta, &setting_key("mode")),
        Some(&HostValue::String("default".to_owned()))
    );

    expect_ok(store.select_profile(&work_id), "select work");
    let resolved = expect_ok(
        store.resolve_active(&defaults, &schemas),
        "resolve active work",
    );
    assert_eq!(resolved.profile_id(), Some(&work_id));
    assert_eq!(resolved.model(), Some(&profile_model));
    assert_eq!(resolved.default_app(), Some(&zeta));
    let apps: Vec<&str> = resolved
        .app_settings()
        .iter()
        .map(|block| block.app_id().as_str())
        .collect();
    assert_eq!(apps, ["lua.alpha", "lua.zeta"]);
    assert_eq!(
        resolved.setting(&alpha, &setting_key("limit")),
        Some(&HostValue::Integer(7))
    );
    assert_eq!(
        resolved.setting(&alpha, &setting_key("label")),
        Some(&HostValue::String("default".to_owned()))
    );
    assert_eq!(
        resolved.setting(&alpha, &setting_key("flag")),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(
        resolved.setting(&zeta, &setting_key("mode")),
        Some(&HostValue::String("default".to_owned()))
    );
    assert_eq!(
        expect_ok(
            store.resolve_profile(&work_id, &defaults, &schemas),
            "resolve work explicitly"
        ),
        resolved
    );

    let inherited = expect_ok(
        store.resolve_profile(&inherit_id, &defaults, &schemas),
        "resolve inheriting profile",
    );
    assert_eq!(inherited.profile_id(), Some(&inherit_id));
    assert_eq!(inherited.model(), Some(&default_model));
    assert_eq!(inherited.default_app(), Some(&alpha));
    assert_eq!(
        inherited.setting(&alpha, &setting_key("limit")),
        Some(&HostValue::Integer(1))
    );
    expect_profile_error(
        store.resolve_profile(&profile_id("missing"), &defaults, &schemas),
        RuntimeErrorCode::ProfileNotFound,
        "resolve missing profile",
    );
    expect_code(
        ProfileDefaults::new()
            .with_app_settings(app_settings(
                "lua.alpha",
                &[("limit", HostValue::Integer(1))],
            ))
            .and_then(|defaults| {
                defaults.with_app_settings(app_settings(
                    "lua.alpha",
                    &[("limit", HostValue::Integer(2))],
                ))
            }),
        "duplicate default app settings block",
    );
}

#[test]
fn profile_resolution_rejects_invalid_overrides_and_missing_required_settings() {
    let schemas = app_schemas(&[(
        "lua.alpha",
        &[
            ("limit", SettingKind::Integer, true),
            ("label", SettingKind::String, false),
        ],
    )]);
    let alpha = app_id("lua.alpha");
    let defaults = ProfileDefaults::new();
    let mut store = ProfileStore::new();

    let wrong_kind = expect_ok(
        Profile::new(profile_id("wrong-kind"), profile_name("Wrong Kind")).with_app_settings(
            app_settings(
                "lua.alpha",
                &[("limit", HostValue::String("four".to_owned()))],
            ),
        ),
        "wrong-kind profile",
    );
    expect_profile_error(
        store.create_profile(wrong_kind, &schemas),
        RuntimeErrorCode::ProfileInvalid,
        "wrong-kind override",
    );

    let foreign_key = expect_ok(
        Profile::new(profile_id("foreign"), profile_name("Foreign")).with_app_settings(
            app_settings(
                "lua.alpha",
                &[
                    ("limit", HostValue::Integer(1)),
                    ("foreign.key", HostValue::Bool(true)),
                ],
            ),
        ),
        "foreign-key profile",
    );
    expect_profile_error(
        store.create_profile(foreign_key, &schemas),
        RuntimeErrorCode::ProfileInvalid,
        "foreign-key override",
    );

    let incomplete_id = profile_id("incomplete");
    let incomplete = expect_ok(
        Profile::new(incomplete_id.clone(), profile_name("Incomplete"))
            .with_default_app(alpha.clone())
            .with_app_settings(app_settings(
                "lua.alpha",
                &[("label", HostValue::String("only label".to_owned()))],
            )),
        "incomplete profile",
    );
    expect_ok(
        store.create_profile(incomplete, &schemas),
        "create incomplete profile",
    );
    let error = expect_profile_error(
        store.resolve_profile(&incomplete_id, &defaults, &schemas),
        RuntimeErrorCode::ProfileInvalid,
        "missing required setting",
    );
    assert!(
        error.message().contains("requires setting `limit`"),
        "{}",
        error.message()
    );

    let valid_defaults = expect_ok(
        ProfileDefaults::new().with_app_settings(app_settings(
            "lua.alpha",
            &[("limit", HostValue::Integer(3))],
        )),
        "defaults with required setting",
    );
    let resolved = expect_ok(
        store.resolve_profile(&incomplete_id, &valid_defaults, &schemas),
        "required setting inherited from defaults",
    );
    assert_eq!(
        resolved.setting(&alpha, &setting_key("limit")),
        Some(&HostValue::Integer(3))
    );
    assert_eq!(
        resolved.setting(&alpha, &setting_key("label")),
        Some(&HostValue::String("only label".to_owned()))
    );

    let invalid_defaults = expect_ok(
        ProfileDefaults::new().with_app_settings(app_settings(
            "lua.alpha",
            &[("limit", HostValue::String("bad".to_owned()))],
        )),
        "invalid defaults",
    );
    expect_profile_error(
        store.resolve_active(&invalid_defaults, &schemas),
        RuntimeErrorCode::ProfileInvalid,
        "invalid default override",
    );

    let app_only_id = profile_id("app-only");
    let app_only =
        Profile::new(app_only_id.clone(), profile_name("App Only")).with_default_app(alpha.clone());
    expect_ok(
        store.create_profile(app_only, &schemas),
        "create app-only profile",
    );
    let error = expect_profile_error(
        store.resolve_profile(&app_only_id, &defaults, &schemas),
        RuntimeErrorCode::ProfileInvalid,
        "default app missing required settings",
    );
    assert!(
        error.message().contains("requires setting `limit`"),
        "{}",
        error.message()
    );
}

#[test]
fn profile_json_codec_round_trips_full_store_deterministically() {
    let schemas = AppConfigSchemas::new();
    let mut store = ProfileStore::new();
    let alpha_id = profile_id("alpha");
    let zeta_id = profile_id("zeta");
    let mut host_map = BTreeMap::new();
    let _previous = host_map.insert("nested".to_owned(), HostValue::Bool(true));
    let _previous = host_map.insert(
        "items".to_owned(),
        HostValue::array([HostValue::Null, HostValue::Integer(-1)]),
    );
    let alpha_settings = app_settings(
        "lua.alpha",
        &[
            ("null", HostValue::Null),
            ("bool", HostValue::Bool(false)),
            ("integer", HostValue::Integer(-42)),
            ("float", HostValue::Float(1.5)),
            ("whole.float", HostValue::Float(2.0)),
            ("string", HostValue::String("profile text".to_owned())),
            (
                "escaped.string",
                HostValue::String("quote\" slash\\ line\n".to_owned()),
            ),
            (
                "array",
                HostValue::array([HostValue::Integer(1), HostValue::String("two".to_owned())]),
            ),
            ("map", HostValue::Map(host_map)),
        ],
    );
    let alpha = expect_ok(
        Profile::new(alpha_id.clone(), profile_name("Alpha"))
            .with_model(ModelSelection::new(
                provider_id("local.ollama"),
                model_id("meta-llama/Llama-3.1-8B-Instruct"),
            ))
            .with_default_app(app_id("lua.alpha"))
            .with_app_settings(alpha_settings),
        "alpha profile",
    );
    let zeta = Profile::new(zeta_id.clone(), profile_name("Zeta"));
    expect_ok(store.create_profile(zeta.clone(), &schemas), "create zeta");
    expect_ok(
        store.create_profile(alpha.clone(), &schemas),
        "create alpha",
    );
    expect_ok(store.select_profile(&alpha_id), "select alpha");

    let codec = ProfileJsonCodec::new();
    let encoded = expect_ok(codec.encode(&store), "encode store");
    assert!(
        encoded.contains("\"schema\": \"profile/v1\""),
        "encoded document must carry the profile/v1 schema marker: {encoded}"
    );
    let decoded = expect_ok(codec.decode(&encoded), "decode store");
    assert_eq!(decoded, store);
    assert_eq!(decoded.active_profile_id(), Some(&alpha_id));
    assert_eq!(
        expect_ok(codec.encode(&decoded), "re-encode decoded store"),
        encoded
    );
    let alpha_position = expect_some(encoded.find("\"id\": \"alpha\""), "alpha profile order");
    let zeta_position = expect_some(encoded.find("\"id\": \"zeta\""), "zeta profile order");
    assert!(
        alpha_position < zeta_position,
        "profiles must encode in ascending profile id order"
    );

    let mut reverse_store = ProfileStore::new();
    expect_ok(
        reverse_store.create_profile(alpha, &schemas),
        "create alpha first",
    );
    expect_ok(
        reverse_store.create_profile(zeta, &schemas),
        "create zeta second",
    );
    expect_ok(reverse_store.select_profile(&alpha_id), "select alpha");
    assert_eq!(
        expect_ok(codec.encode(&reverse_store), "re-encode reversed store"),
        encoded
    );
}

#[test]
fn profile_json_codec_rejects_unknown_malformed_version_and_duplicate_documents() {
    let codec = ProfileJsonCodec::new();
    let minimal = r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default"}],"active_profile":"default"}"#;
    let decoded = expect_ok(codec.decode(minimal), "minimal valid document");
    assert_eq!(
        decoded.active_profile_id().map(ProfileId::as_str),
        Some("default")
    );
    assert_eq!(decoded.list_profiles().len(), 1);
    let empty = expect_ok(
        codec.decode(r#"{"schema":"profile/v1","profiles":[]}"#),
        "valid empty document",
    );
    assert!(empty.list_profiles().is_empty());
    assert!(empty.active_profile_id().is_none());

    for source in [
        r#"{"schema":"profile/v2","profiles":[]}"#,
        r#"{"schema":"legacy","profiles":[]}"#,
    ] {
        expect_profile_error(
            codec.decode(source),
            RuntimeErrorCode::ProfileUnsupported,
            "unsupported profile document version",
        );
    }

    let invalid_documents = [
        r#"{"schema":"profile/v1""#,
        r#"[]"#,
        r#"{"profiles":[]}"#,
        r#"{"schema":"profile/v1"}"#,
        r#"{"schema":1,"profiles":[]}"#,
        r#"{"schema":"profile/v1","profiles":[],"credentials":{}}"#,
        r#"{"schema":"profile/v1","profiles":{}}"#,
        r#"{"schema":"profile/v1","profiles":[],"active_profile":1}"#,
        r#"{"schema":"profile/v1","profiles":[],"active_profile":"missing"}"#,
        r#"{"schema":"profile/v1","profiles":[1]}"#,
        r#"{"schema":"profile/v1","profiles":[{"name":"Default"}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default"}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"Default","name":"Default"}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"   "}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","extra":true}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","model":"local/model"}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","model":{"provider":"local","model":"qwen2.5:7b","api_key":"secret"}}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","model":{"provider":"Local","model":"qwen2.5:7b"}}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","model":{"provider":"local","model":"bad model"}}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","model":{"model":"qwen2.5:7b"}}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","default_app":"Bad/App"}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","apps":{}}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","apps":[{"app_id":"lua.alpha","settings":{},"extra":true}]}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","apps":[{"app_id":"lua.alpha"}]}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","apps":[{"app_id":"lua.alpha","settings":[]}]}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","apps":[{"app_id":"lua.alpha","settings":{"Bad Key":1}}]}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default"},{"id":"default","name":"Duplicate"}]}"#,
        r#"{"schema":"profile/v1","schema":"profile/v1","profiles":[]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","id":"other","name":"Default"}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","model":{"provider":"local","provider":"local","model":"qwen2.5:7b"}}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","apps":[{"app_id":"lua.alpha","settings":{"a":1,"a":2}}]}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","apps":[{"app_id":"lua.alpha","settings":{"a":1,"\u0061":2}}]}]}"#,
        r#"{"schema":"profile/v1","profiles":[{"id":"default","name":"Default","apps":[{"app_id":"lua.alpha","settings":{}},{"app_id":"lua.alpha","settings":{}}]}]}"#,
    ];
    for source in invalid_documents {
        expect_profile_error(
            codec.decode(source),
            RuntimeErrorCode::ProfileInvalid,
            "invalid profile document",
        );
    }

    let oversized = format!(
        r#"{{"schema":"profile/v1","profiles":[{{"id":"default","name":"Default","apps":[{{"app_id":"lua.alpha","settings":{{"big":"{}"}}}}]}}]}}"#,
        "x".repeat(ValueLimits::default().max_string_bytes + 1)
    );
    expect_profile_error(
        codec.decode(&oversized),
        RuntimeErrorCode::ProfileInvalid,
        "oversized setting value",
    );

    let mut nested = String::from("null");
    for _ in 0..=ValueLimits::default().max_depth {
        nested = format!("[{nested}]");
    }
    let deeply_nested = format!(
        r#"{{"schema":"profile/v1","profiles":[{{"id":"default","name":"Default","apps":[{{"app_id":"lua.alpha","settings":{{"deep":{nested}}}}}]}}]}}"#
    );
    expect_profile_error(
        codec.decode(&deeply_nested),
        RuntimeErrorCode::ProfileInvalid,
        "deeply nested setting value",
    );
}

#[test]
fn profile_engine_source_has_no_capability_broker_or_grant_dependency() {
    let sources = [
        ("mod.rs", include_str!("mod.rs")),
        ("identity.rs", include_str!("identity.rs")),
        ("protocol.rs", include_str!("protocol.rs")),
        ("schema.rs", include_str!("schema.rs")),
        ("settings.rs", include_str!("settings.rs")),
        ("store.rs", include_str!("store.rs")),
        ("merge.rs", include_str!("merge.rs")),
        ("codec.rs", include_str!("codec.rs")),
        ("storage.rs", include_str!("storage.rs")),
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
        code.contains("pub struct ProfileStore"),
        "the scan must inspect the profile store source"
    );
    for forbidden in [
        "HostCapabilityBroker",
        "CapabilityGrant",
        "CapabilityDeclaration",
        "CapabilityRequest",
        "approve(",
    ] {
        assert!(
            !code.contains(forbidden),
            "profile engine code must not depend on `{forbidden}`"
        );
    }
}
