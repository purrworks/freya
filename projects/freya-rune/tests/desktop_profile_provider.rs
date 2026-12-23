//! Profile loading and provider resolution in the desktop composition root.
//!
//! These tests drive the public `freya_rune::desktop` composition API with
//! deterministic temporary `profile/v1` files and a real `freya-runtime`
//! instance. They assert the explicit provider-less fallback, scripted provider
//! wiring into a live Lua model call, fail-closed profile and provider errors,
//! exposed app settings/default app without capability grants, and profile
//! precedence over host defaults.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use freya_rune::desktop::{
    self, compose_desktop, DesktopConfig, DesktopError, BUILTIN_DEMO_VIEW_ID, SCRIPTED_PROVIDER_ID,
    SCRIPTED_PROVIDER_MODEL, SCRIPTED_PROVIDER_MODEL_REF, SCRIPTED_PROVIDER_TEXT,
};
use freya_runtime::{
    AppConfigSchemas, HostValue, LuaPackage, ModelId, ModelSelection, PackageId, PackageSource,
    Profile, ProfileAppSettings, ProfileConfigAdapter, ProfileDefaults, ProfileFileAdapter,
    ProfileId, ProfileJsonCodec, ProfileName, ProfileStore, ProviderId, RuntimeErrorCode,
    SettingKey, UiSnapshot,
};

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_desktop_error(
    result: Result<desktop::DesktopComposition, DesktopError>,
    context: &str,
) -> DesktopError {
    match result {
        Ok(_) => panic!("{context}: expected a structured desktop error"),
        Err(error) => error,
    }
}

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    loop {
        let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-rune-desktop-profile-{label}-{}-{counter}",
            std::process::id()
        ));
        expect_ok(fs::create_dir_all(&path), "create test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn profile_path(&self) -> PathBuf {
        self.path.join("profiles.json")
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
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

fn model_selection(provider: &str, model: &str) -> ModelSelection {
    ModelSelection::new(
        expect_ok(ProviderId::new(provider), "valid provider id"),
        expect_ok(ModelId::new(model), "valid model id"),
    )
}

fn app_settings(
    app: &str,
    values: impl IntoIterator<Item = (&'static str, HostValue)>,
) -> ProfileAppSettings {
    expect_ok(
        ProfileAppSettings::new(
            package_id(app),
            values
                .into_iter()
                .map(|(key, value)| (setting_key(key), value)),
        ),
        "valid profile app settings",
    )
}

fn save_store(path: &Path, store: &ProfileStore) {
    expect_ok(
        ProfileFileAdapter::new(path).save(store),
        "save profile store",
    );
}

fn store_with_active(profile: Profile) -> ProfileStore {
    let mut store = ProfileStore::new();
    expect_ok(
        store.create_profile(profile, &AppConfigSchemas::new()),
        "create profile",
    );
    expect_ok(
        store.select_profile(&profile_id("selected")),
        "select profile",
    );
    store
}

fn write_app_package(
    root: &Path,
    directory: &str,
    id: &str,
    title: &str,
    settings: &[(&str, &str)],
) {
    let package_root = root.join(directory);
    expect_ok(
        fs::create_dir_all(package_root.join("host")),
        "create fixture package host",
    );
    let mut manifest = format!(
        "schema = \"manifest/v1\"\nid = \"{id}\"\nkind = \"app\"\nversion = \"1.0.0\"\napi_version = 1\nengine = \"lua5.4\"\nentry = \"host/init.lua\"\n\n[metadata]\ntitle = \"{title}\"\n"
    );
    if !settings.is_empty() {
        manifest.push_str("\n[config]\nsettings = [\n");
        for (key, kind) in settings {
            manifest.push_str(&format!(
                "  {{ key = \"{key}\", kind = \"{kind}\", required = false, description = \"Fixture setting\" }},\n"
            ));
        }
        manifest.push_str("]\n");
    }
    expect_ok(
        fs::write(package_root.join("app.toml"), manifest),
        "write fixture package manifest",
    );
    expect_ok(
        fs::write(
            package_root.join("host").join("init.lua"),
            r#"freya.app.command("ready", function() return { ready = true } end)"#,
        ),
        "write fixture package entry",
    );
}

fn snapshot_has_text(snapshot: &UiSnapshot, expected: &str) -> bool {
    fn node_has_text(node: &freya_runtime::UiNode, expected: &str) -> bool {
        match node {
            freya_runtime::UiNode::Column { children, .. }
            | freya_runtime::UiNode::Row { children, .. }
            | freya_runtime::UiNode::Panel { children, .. }
            | freya_runtime::UiNode::Scroll { children, .. } => {
                children.iter().any(|child| node_has_text(child, expected))
            }
            freya_runtime::UiNode::Text { text, .. } => text == expected,
            freya_runtime::UiNode::Button { label, .. } => label == expected,
            freya_runtime::UiNode::Spacer { .. }
            | freya_runtime::UiNode::Divider { .. }
            | freya_runtime::UiNode::TextInput { .. }
            | freya_runtime::UiNode::Select { .. }
            | freya_runtime::UiNode::Checkbox { .. }
            | freya_runtime::UiNode::Image { .. } => false,
        }
    }
    snapshot
        .views()
        .iter()
        .any(|view| node_has_text(view.tree().root(), expected))
}

const MODEL_APP_SOURCE: &str = r#"
freya.app.command("generate", function(input)
    local reply = freya.llm.generate({
        prompt = input.prompt,
        model = "scripted/freya.local"
    })
    return {
        text = reply.text,
        model = reply.model,
        finish = reply.finish
    }
end)
"#;

#[test]
fn no_configured_profile_composes_a_provider_less_runtime_for_the_builtin_demo() {
    let composition = expect_ok(
        compose_desktop(&DesktopConfig::new()),
        "compose provider-less desktop",
    );
    assert!(composition.provider().is_none());
    assert_eq!(composition.resolved_profile().profile_id(), None);
    assert_eq!(composition.resolved_profile().model(), None);
    assert_eq!(composition.resolved_profile().default_app(), None);
    assert!(composition.resolved_profile().app_settings().is_empty());

    let runtime = composition.runtime();
    let instance = expect_ok(
        block_on(runtime.start_app(desktop::builtin_demo_package(), Vec::new())),
        "start built-in demo",
    );
    let snapshot = expect_ok(runtime.ui_snapshot(&instance), "read demo snapshot");
    assert_eq!(snapshot.views().len(), 1);
    assert_eq!(
        snapshot.views()[0].contribution_id().as_str(),
        BUILTIN_DEMO_VIEW_ID
    );
    assert!(snapshot_has_text(&snapshot, "Clicks: 0"));
    expect_ok(block_on(runtime.stop_app(&instance)), "stop built-in demo");

    let shell = expect_ok(composition.build_shell(), "build desktop shell");
    expect_ok(desktop::start_builtin_demo(&shell), "submit demo launch");
    shell.controller().shutdown();

    let directory = TestDirectory::new("empty-store");
    let path = directory.profile_path();
    save_store(&path, &ProfileStore::new());
    let empty_composition = expect_ok(
        compose_desktop(&DesktopConfig::new().with_profile_path(&path)),
        "compose desktop from empty profile document",
    );
    assert!(empty_composition.provider().is_none());
    assert_eq!(empty_composition.resolved_profile().profile_id(), None);
}

#[test]
fn a_configured_profile_with_the_registered_scripted_provider_runs_a_lua_model_call() {
    let profile = Profile::new(profile_id("selected"), profile_name("Selected")).with_model(
        model_selection(SCRIPTED_PROVIDER_ID, SCRIPTED_PROVIDER_MODEL),
    );
    let store = store_with_active(profile);
    let directory = TestDirectory::new("scripted-provider");
    let path = directory.profile_path();
    save_store(&path, &store);

    let composition = expect_ok(
        compose_desktop(&DesktopConfig::new().with_profile_path(&path)),
        "compose configured desktop",
    );
    assert_eq!(
        composition
            .resolved_profile()
            .profile_id()
            .map(ProfileId::as_str),
        Some("selected")
    );
    assert_eq!(
        composition
            .resolved_profile()
            .model()
            .map(ModelSelection::as_provider_model),
        Some((SCRIPTED_PROVIDER_ID, SCRIPTED_PROVIDER_MODEL))
    );
    let binding = match composition.provider() {
        Some(binding) => binding,
        None => panic!("a configured profile must bind a provider"),
    };
    assert_eq!(binding.provider_id(), SCRIPTED_PROVIDER_ID);
    assert_eq!(binding.model(), SCRIPTED_PROVIDER_MODEL_REF);

    let runtime = composition.runtime();
    let app = LuaPackage::new("lua.desktop.model", "1.0.0").with_source(PackageSource::inline(
        MODEL_APP_SOURCE,
        "@lua.desktop.model/init.lua",
    ));
    let instance = expect_ok(
        block_on(runtime.start_app(app, Vec::new())),
        "start model app",
    );
    let mut input = BTreeMap::new();
    let _previous = input.insert(
        "prompt".to_owned(),
        HostValue::String("say hello".to_owned()),
    );
    let outcome = expect_ok(
        block_on(runtime.run(&instance, "generate", HostValue::Map(input))),
        "run model command",
    );
    assert_eq!(
        outcome.value().get("text"),
        Some(&HostValue::String(SCRIPTED_PROVIDER_TEXT.to_owned()))
    );
    assert_eq!(
        outcome.value().get("model"),
        Some(&HostValue::String(SCRIPTED_PROVIDER_MODEL_REF.to_owned()))
    );
    assert_eq!(
        outcome.value().get("finish"),
        Some(&HostValue::String("stop".to_owned()))
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop model app");
}

#[test]
fn malformed_unsupported_missing_and_oversized_profiles_fail_with_structured_errors() {
    let directory = TestDirectory::new("invalid-profiles");
    let missing = directory.path().join("missing.json");
    let error = expect_desktop_error(
        compose_desktop(&DesktopConfig::new().with_profile_path(&missing)),
        "missing profile path",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ProfileIo.as_str());
    assert_eq!(error.exit_code(), desktop::EXIT_CODE_STARTUP_FAILURE);
    assert!(matches!(&error, DesktopError::ProfileLoad(_)));
    assert!(
        format!("{error}").contains("failed to load the desktop profile"),
        "{error}"
    );
    assert!(std::error::Error::source(&error).is_some());

    let malformed = directory.path().join("malformed.json");
    expect_ok(
        fs::write(&malformed, "{ not json"),
        "write malformed profile",
    );
    let error = expect_desktop_error(
        compose_desktop(&DesktopConfig::new().with_profile_path(&malformed)),
        "malformed profile",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ProfileInvalid.as_str());
    assert!(matches!(&error, DesktopError::ProfileLoad(_)));

    let unsupported = directory.path().join("unsupported.json");
    expect_ok(
        fs::write(&unsupported, r#"{"schema":"profile/v2","profiles":[]}"#),
        "write unsupported profile",
    );
    let error = expect_desktop_error(
        compose_desktop(&DesktopConfig::new().with_profile_path(&unsupported)),
        "unsupported profile version",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ProfileUnsupported.as_str());
    assert!(matches!(&error, DesktopError::ProfileLoad(_)));

    let oversized = directory.path().join("oversized.json");
    expect_ok(
        fs::write(
            &oversized,
            vec![b' '; ProfileJsonCodec::MAX_DOCUMENT_BYTES + 1],
        ),
        "write oversized profile",
    );
    let error = expect_desktop_error(
        compose_desktop(&DesktopConfig::new().with_profile_path(&oversized)),
        "oversized profile",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ProfileInvalid.as_str());
    assert!(matches!(&error, DesktopError::ProfileLoad(_)));
}

#[test]
fn invalid_model_selection_is_rejected_without_provider_fallback() {
    let directory = TestDirectory::new("invalid-selection");
    let path = directory.profile_path();
    expect_ok(
        fs::write(
            &path,
            r#"{
  "schema": "profile/v1",
  "active_profile": "selected",
  "profiles": [
    {
      "id": "selected",
      "name": "Selected",
      "model": { "provider": "scripted", "model": "bad model" }
    }
  ]
}"#,
        ),
        "write invalid model selection profile",
    );
    let error = expect_desktop_error(
        compose_desktop(&DesktopConfig::new().with_profile_path(&path)),
        "invalid model selection",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ProfileInvalid.as_str());
    assert!(matches!(&error, DesktopError::ProfileLoad(_)));
    assert!(format!("{error}").contains("model"), "{error}");
}

#[test]
fn an_unregistered_provider_fails_without_falling_back_to_the_scripted_provider() {
    let profile = Profile::new(profile_id("selected"), profile_name("Selected"))
        .with_model(model_selection("local.ollama", "qwen2.5:7b"));
    let store = store_with_active(profile);
    let directory = TestDirectory::new("unknown-provider");
    let path = directory.profile_path();
    save_store(&path, &store);

    let error = expect_desktop_error(
        compose_desktop(&DesktopConfig::new().with_profile_path(&path)),
        "unregistered provider",
    );
    assert_eq!(error.code(), "PROVIDER_RESOLUTION_FAILED");
    assert_eq!(error.exit_code(), desktop::EXIT_CODE_STARTUP_FAILURE);
    match &error {
        DesktopError::ProviderResolution {
            provider,
            model,
            source,
        } => {
            assert_eq!(provider, "local.ollama");
            assert_eq!(model, "qwen2.5:7b");
            let detail = source.to_string();
            assert!(detail.contains("Unsupported"), "{detail}");
            assert!(detail.contains("no model provider adapter"), "{detail}");
            assert!(detail.contains("local.ollama"), "{detail}");
        }
        other => panic!("expected provider resolution error, got {other:?}"),
    }
    assert!(std::error::Error::source(&error).is_some());
    let display = error.to_string();
    assert!(display.contains("local.ollama"), "{display}");
    assert!(display.contains("qwen2.5:7b"), "{display}");
}

#[test]
fn profile_default_app_and_settings_are_exposed_without_capability_grants() {
    let app = "lua.desktop.profile";
    let settings = app_settings(
        app,
        [
            ("capability.model", HostValue::Bool(true)),
            ("greeting", HostValue::String("hello".to_owned())),
        ],
    );
    let profile = expect_ok(
        Profile::new(profile_id("selected"), profile_name("Selected"))
            .with_default_app(package_id(app))
            .with_app_settings(settings),
        "profile with app settings",
    );
    let store = store_with_active(profile);
    let directory = TestDirectory::new("app-settings");
    let path = directory.profile_path();
    save_store(&path, &store);
    let package_root = directory.path().join("bundles");
    write_app_package(
        &package_root,
        "profile-app",
        app,
        "Profile App",
        &[("capability.model", "bool"), ("greeting", "string")],
    );

    let composition = expect_ok(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&package_root)
                .with_profile_path(&path),
        ),
        "compose profile with app settings",
    );
    assert!(composition.provider().is_none());
    let resolved = composition.resolved_profile();
    assert_eq!(resolved.default_app().map(PackageId::as_str), Some(app));
    assert_eq!(
        composition
            .default_app_bundle()
            .map(|bundle| bundle.app_id().as_str()),
        Some(app)
    );
    assert_eq!(
        resolved.setting(&package_id(app), &setting_key("capability.model")),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(
        resolved.setting(&package_id(app), &setting_key("greeting")),
        Some(&HostValue::String("hello".to_owned()))
    );

    let runtime = composition.runtime();
    let source = "freya.app.command(\"ready\", function() return { ready = true } end)";
    let package = LuaPackage::new(app, "1.0.0").with_source(PackageSource::inline(
        source,
        "@lua.desktop.profile/init.lua",
    ));
    let instance = expect_ok(
        block_on(runtime.start_app(package, Vec::new())),
        "start profile app",
    );
    let grants = expect_ok(
        runtime.effective_plugin_capabilities(&instance, app),
        "read effective capability grants",
    );
    assert!(
        grants.is_empty(),
        "profile settings must not grant any capability authority"
    );
    expect_ok(block_on(runtime.stop_app(&instance)), "stop profile app");
}

#[test]
fn the_active_profile_overrides_host_defaults_while_absent_values_inherit_them() {
    let defaults = expect_ok(
        ProfileDefaults::new()
            .with_model(model_selection(SCRIPTED_PROVIDER_ID, "defaults.model"))
            .with_default_app(package_id("defaults.app"))
            .with_app_settings(app_settings(
                "defaults.app",
                [
                    ("inherited", HostValue::Integer(1)),
                    ("shared", HostValue::String("defaults".to_owned())),
                ],
            )),
        "profile defaults",
    );
    let selected = expect_ok(
        Profile::new(profile_id("selected"), profile_name("Selected"))
            .with_model(model_selection(
                SCRIPTED_PROVIDER_ID,
                SCRIPTED_PROVIDER_MODEL,
            ))
            .with_default_app(package_id("profile.app"))
            .with_app_settings(app_settings(
                "defaults.app",
                [
                    ("shared", HostValue::String("profile".to_owned())),
                    ("added", HostValue::Bool(true)),
                ],
            ))
            .and_then(|profile| {
                profile.with_app_settings(app_settings(
                    "profile.app",
                    [("extra", HostValue::Integer(2))],
                ))
            }),
        "selected profile",
    );
    let store = store_with_active(selected);
    let directory = TestDirectory::new("defaults-override");
    let path = directory.profile_path();
    save_store(&path, &store);
    let package_root = directory.path().join("bundles");
    write_app_package(
        &package_root,
        "defaults-app",
        "defaults.app",
        "Defaults App",
        &[
            ("inherited", "integer"),
            ("shared", "string"),
            ("added", "bool"),
        ],
    );
    write_app_package(
        &package_root,
        "profile-app",
        "profile.app",
        "Profile App",
        &[("extra", "integer")],
    );

    let defaults_composition = expect_ok(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&package_root)
                .with_profile_defaults(defaults.clone()),
        ),
        "compose defaults alone",
    );
    assert_eq!(defaults_composition.resolved_profile().profile_id(), None);
    assert_eq!(
        defaults_composition
            .resolved_profile()
            .model()
            .map(ModelSelection::as_provider_model),
        Some((SCRIPTED_PROVIDER_ID, "defaults.model"))
    );
    assert_eq!(
        defaults_composition
            .provider()
            .map(desktop::DesktopProviderBinding::model),
        Some("scripted/defaults.model")
    );
    assert_eq!(
        defaults_composition
            .resolved_profile()
            .default_app()
            .map(PackageId::as_str),
        Some("defaults.app")
    );

    let composition = expect_ok(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&package_root)
                .with_profile_path(&path)
                .with_profile_defaults(defaults),
        ),
        "compose profile over defaults",
    );
    assert_eq!(
        composition
            .resolved_profile()
            .profile_id()
            .map(ProfileId::as_str),
        Some("selected")
    );
    assert_eq!(
        composition
            .resolved_profile()
            .model()
            .map(ModelSelection::as_provider_model),
        Some((SCRIPTED_PROVIDER_ID, SCRIPTED_PROVIDER_MODEL))
    );
    assert_eq!(
        composition
            .provider()
            .map(desktop::DesktopProviderBinding::model),
        Some(SCRIPTED_PROVIDER_MODEL_REF)
    );
    assert_eq!(
        composition
            .resolved_profile()
            .default_app()
            .map(PackageId::as_str),
        Some("profile.app")
    );
    let resolved = composition.resolved_profile();
    let defaults_app = package_id("defaults.app");
    assert_eq!(
        resolved.setting(&defaults_app, &setting_key("inherited")),
        Some(&HostValue::Integer(1))
    );
    assert_eq!(
        resolved.setting(&defaults_app, &setting_key("shared")),
        Some(&HostValue::String("profile".to_owned()))
    );
    assert_eq!(
        resolved.setting(&defaults_app, &setting_key("added")),
        Some(&HostValue::Bool(true))
    );
    assert_eq!(
        resolved.setting(&package_id("profile.app"), &setting_key("extra")),
        Some(&HostValue::Integer(2))
    );
}
