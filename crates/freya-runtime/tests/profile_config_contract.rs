//! Contract tests for the generic host profile configuration engine.
//!
//! These tests drive the public crate-root API. They assert the file-backed
//! config adapter round-trips and atomically replaces `profile/v1` documents,
//! reports missing paths and write failures as structured errors without
//! panicking or leaving temporary files, that profile model selection bounds
//! match the host provider catalog selection seam, and that profile operations
//! never create capability grants.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use freya_capabilities::ProviderSelection;
use freya_kernel::{Generation, Scope};
use freya_runtime::{
    AppConfigSchemas, CallContext, CapabilityDeclaration, CapabilityRequest, CapabilitySubject,
    ConfigSchema, HostCapabilityBroker, HostValue, ModelId, ModelSelection, PackageId, Profile,
    ProfileAppSettings, ProfileConfigAdapter, ProfileDefaults, ProfileFileAdapter, ProfileId,
    ProfileName, ProfileStore, ProviderId, RuntimeError, RuntimeErrorCode, SettingDeclaration,
    SettingKey, SettingKind,
};

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_error<T>(result: Result<T, RuntimeError>, context: &str) -> RuntimeError {
    match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    }
}

fn profile_id(value: &str) -> ProfileId {
    expect_ok(ProfileId::new(value), "valid profile id")
}

fn profile_name(value: &str) -> ProfileName {
    expect_ok(ProfileName::new(value), "valid profile name")
}

fn package_id(value: &str) -> PackageId {
    expect_ok(PackageId::new(value), "valid package id")
}

fn setting_key(value: &str) -> SettingKey {
    expect_ok(SettingKey::new(value), "valid setting key")
}

fn app_schemas() -> AppConfigSchemas {
    let mut schemas = AppConfigSchemas::new();
    let config = expect_ok(
        ConfigSchema::new([expect_ok(
            SettingDeclaration::new(
                setting_key("result.limit"),
                SettingKind::Integer,
                true,
                None,
            ),
            "valid setting declaration",
        )]),
        "valid config schema",
    );
    expect_ok(
        schemas.insert(package_id("purrworks.research"), config),
        "register app schema",
    );
    schemas
}

fn sample_store() -> ProfileStore {
    let schemas = app_schemas();
    let app = package_id("purrworks.research");
    let settings = expect_ok(
        ProfileAppSettings::new(
            app.clone(),
            [(setting_key("result.limit"), HostValue::Integer(5))],
        ),
        "valid profile app settings",
    );
    let profile = expect_ok(
        Profile::new(profile_id("default"), profile_name("Default Profile"))
            .with_model(ModelSelection::new(
                expect_ok(ProviderId::new("local.ollama"), "valid provider id"),
                expect_ok(ModelId::new("qwen2.5:7b"), "valid model id"),
            ))
            .with_default_app(app)
            .with_app_settings(settings),
        "valid profile",
    );
    let mut store = ProfileStore::new();
    expect_ok(
        store.create_profile(profile, &schemas),
        "create profile in sample store",
    );
    expect_ok(
        store.select_profile(&profile_id("default")),
        "select sample profile",
    );
    store
}

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-profile-{label}-{}-{counter}",
            std::process::id()
        ));
        expect_ok(fs::create_dir_all(&path), "create test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn directory_entries(directory: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let entries = expect_ok(fs::read_dir(directory), "read test directory");
    for entry in entries {
        let entry = expect_ok(entry, "read test directory entry");
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    names
}

#[test]
fn profile_file_adapter_round_trips_and_overwrites_documents_atomically() {
    let directory = TestDirectory::new("roundtrip");
    let path = directory.path().join("profiles.json");
    let adapter = ProfileFileAdapter::new(&path);
    assert_eq!(adapter.path(), path.as_path());

    let store = sample_store();
    expect_ok(adapter.save(&store), "save sample store");
    let loaded = expect_ok(adapter.load(), "load saved store");
    assert_eq!(loaded, store);
    assert_eq!(
        loaded.active_profile_id().map(ProfileId::as_str),
        Some("default")
    );
    assert_eq!(directory_entries(directory.path()), ["profiles.json"]);

    let schemas = app_schemas();
    let app = package_id("purrworks.research");
    let updated_profile = expect_ok(
        Profile::new(profile_id("default"), profile_name("Updated Profile"))
            .with_default_app(app.clone())
            .with_app_settings(expect_ok(
                ProfileAppSettings::new(
                    app,
                    [(setting_key("result.limit"), HostValue::Integer(12))],
                ),
                "updated app settings",
            )),
        "updated profile",
    );
    let mut updated = store.clone();
    expect_ok(
        updated.update_profile(updated_profile, &schemas),
        "update sample store",
    );
    expect_ok(adapter.save(&updated), "overwrite saved store");
    let reloaded = expect_ok(adapter.load(), "reload overwritten store");
    assert_eq!(reloaded, updated);
    assert_eq!(
        reloaded.active_profile_id().map(ProfileId::as_str),
        Some("default")
    );
    assert_eq!(directory_entries(directory.path()), ["profiles.json"]);
}

#[test]
fn profile_file_adapter_reports_missing_paths_and_write_failures_structurally() {
    let directory = TestDirectory::new("failures");

    let missing_path = directory.path().join("missing.json");
    let missing_adapter = ProfileFileAdapter::new(&missing_path);
    let error = expect_error(missing_adapter.load(), "load missing profile file");
    assert_eq!(error.code(), RuntimeErrorCode::ProfileIo);
    assert!(!error.message().is_empty());
    assert!(
        error.message().contains("missing.json"),
        "{}",
        error.message()
    );

    let absent_parent = directory.path().join("absent").join("profiles.json");
    let parent_adapter = ProfileFileAdapter::new(&absent_parent);
    let error = expect_error(
        parent_adapter.save(&ProfileStore::new()),
        "save without parent",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ProfileIo);
    assert!(!error.message().is_empty());
    assert!(!absent_parent.exists());
    assert!(!directory.path().join("absent").exists());

    let target_directory = directory.path().join("target-directory");
    expect_ok(fs::create_dir(&target_directory), "create target directory");
    let directory_adapter = ProfileFileAdapter::new(&target_directory);
    let error = expect_error(
        directory_adapter.save(&ProfileStore::new()),
        "save onto directory",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ProfileIo);
    assert!(target_directory.is_dir());
    assert_eq!(
        directory_entries(directory.path()),
        ["target-directory"],
        "failed atomic writes must clean up temporary files"
    );
}

#[test]
fn profile_file_adapter_leaves_existing_file_unchanged_when_encoding_fails() {
    let directory = TestDirectory::new("encoding-failure");
    let path = directory.path().join("profiles.json");
    let adapter = ProfileFileAdapter::new(&path);
    let store = sample_store();
    expect_ok(adapter.save(&store), "save original store");
    let original = expect_ok(fs::read(&path), "read original profile file");

    let mut values = Vec::new();
    for slot in 0..5 {
        values.push((
            setting_key(&format!("slot.{slot}")),
            HostValue::String("x".repeat(1_048_576)),
        ));
    }
    let oversized = expect_ok(
        ProfileAppSettings::new(package_id("lua.large"), values),
        "bounded oversized app settings",
    );
    let profile = expect_ok(
        Profile::new(profile_id("large"), profile_name("Large Profile"))
            .with_app_settings(oversized),
        "large profile",
    );
    let mut oversized_store = ProfileStore::new();
    expect_ok(
        oversized_store.create_profile(profile, &AppConfigSchemas::new()),
        "create large profile",
    );
    let error = expect_error(adapter.save(&oversized_store), "save oversized document");
    assert_eq!(error.code(), RuntimeErrorCode::ProfileInvalid);
    assert!(!error.message().is_empty());
    let preserved = expect_ok(fs::read(&path), "read preserved profile file");
    assert_eq!(preserved, original);
    assert_eq!(directory_entries(directory.path()), ["profiles.json"]);
}

#[test]
fn profile_model_selection_bounds_match_the_provider_catalog_selection() {
    assert_eq!(ProviderId::MAX_BYTES, ProviderSelection::MAX_PROVIDER_BYTES);
    assert_eq!(ModelId::MAX_BYTES, ProviderSelection::MAX_MODEL_BYTES);

    for (provider, model) in [
        ("local", "qwen2.5:7b"),
        ("local.ollama", "meta-llama/Llama-3.1-8B-Instruct"),
        ("vendor.example_1-a", "gpt-4o-mini"),
    ] {
        let selection = ModelSelection::new(
            expect_ok(ProviderId::new(provider), "profile provider id"),
            expect_ok(ModelId::new(model), "profile model id"),
        );
        expect_ok(selection.validate(), "valid profile model selection");
        let (provider_text, model_text) = selection.as_provider_model();
        let catalog = expect_ok(
            ProviderSelection::new(provider_text, model_text),
            "provider catalog selection",
        );
        assert_eq!(catalog.provider(), provider);
        assert_eq!(catalog.model(), model);
    }

    for provider in [
        "",
        "Local",
        "vendor/provider",
        "empty..segment",
        "provider name",
        "-leading",
    ] {
        assert!(
            ProviderId::new(provider).is_err(),
            "profile schema must reject provider {provider:?}"
        );
        assert!(
            ProviderSelection::new(provider, "model").is_err(),
            "provider catalog must reject provider {provider:?}"
        );
    }
    for model in ["", "model name", "model\tname", "模型"] {
        assert!(
            ModelId::new(model).is_err(),
            "profile schema must reject model {model:?}"
        );
        assert!(
            ProviderSelection::new("local", model).is_err(),
            "provider catalog must reject model {model:?}"
        );
    }
}

#[test]
fn profile_operations_never_create_capability_grants() {
    let scope = Scope::new_root();
    let generation = Generation::allocate();
    let context = CallContext::new()
        .with_app("purrworks.research")
        .with_instance("freya.instance.profile")
        .with_plugin("purrworks.research");
    let subject = expect_ok(
        CapabilitySubject::from_call_context(&context, generation, scope.id()),
        "resolve profile test subject",
    );
    let mut broker = HostCapabilityBroker::new();
    expect_ok(
        broker.declare(
            &subject,
            CapabilityDeclaration::new([CapabilityRequest::Model]),
        ),
        "declare model request",
    );

    let app = package_id("purrworks.research");
    let mut schemas = AppConfigSchemas::new();
    expect_ok(
        schemas.insert(
            app.clone(),
            expect_ok(
                ConfigSchema::new([expect_ok(
                    SettingDeclaration::new(
                        setting_key("capability.model"),
                        SettingKind::Bool,
                        false,
                        None,
                    ),
                    "capability-looking setting declaration",
                )]),
                "capability-looking config schema",
            ),
        ),
        "register capability-looking app schema",
    );
    let settings = expect_ok(
        ProfileAppSettings::new(
            app.clone(),
            [(setting_key("capability.model"), HostValue::Bool(true))],
        ),
        "capability-looking app settings",
    );
    let profile = expect_ok(
        Profile::new(profile_id("default"), profile_name("Default"))
            .with_model(ModelSelection::new(
                expect_ok(ProviderId::new("local"), "valid provider id"),
                expect_ok(ModelId::new("qwen2.5:7b"), "valid model id"),
            ))
            .with_default_app(app)
            .with_app_settings(settings),
        "capability-looking profile",
    );
    let mut store = ProfileStore::new();
    expect_ok(
        store.create_profile(profile, &schemas),
        "create capability-looking profile",
    );
    expect_ok(
        store.select_profile(&profile_id("default")),
        "select capability-looking profile",
    );
    let resolved = expect_ok(
        store.resolve_active(&ProfileDefaults::new(), &schemas),
        "resolve capability-looking profile",
    );
    match resolved.model().map(ModelSelection::as_provider_model) {
        Some(("local", "qwen2.5:7b")) => {}
        other => panic!("unexpected resolved model selection: {other:?}"),
    }

    let grants = broker.effective_grants(&subject);
    assert!(
        grants.is_empty(),
        "profile operations must not approve capability grants"
    );
    let error = expect_error(
        broker.check(&subject, &CapabilityRequest::Model),
        "unapproved model request",
    );
    assert_eq!(error.code(), RuntimeErrorCode::CapabilityDenied);
    let error = expect_error(
        broker.check(&subject, &CapabilityRequest::ToolCall),
        "undeclared tool call request",
    );
    assert_eq!(error.code(), RuntimeErrorCode::CapabilityUndeclared);
}
