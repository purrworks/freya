//! Package discovery, bundle loading and launcher integration in the desktop
//! composition root.
//!
//! These tests drive the public `freya_rune::desktop` composition API with
//! deterministic temporary package roots, profile documents, manifest config
//! schemas and the real headless Rune shell. They assert launcher composition
//! from discovered app bundles, profile default-app launch with private plugin
//! mounting, launcher click launch, manifest config-schema validation and
//! fail-closed structured errors for broken packages, bundles and default app
//! selections, plus the built-in demo fallback when no packaged app exists.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use freya_rune::desktop::{
    self, compose_desktop, DesktopComposition, DesktopConfig, DesktopError, BUILTIN_DEMO_APP_ID,
    BUILTIN_DEMO_VIEW_ID,
};
use freya_rune::ShellState;
use freya_runtime::{
    AppConfigSchemas, HostValue, PackageId, Profile, ProfileAppSettings, ProfileConfigAdapter,
    ProfileFileAdapter, ProfileId, ProfileName, ProfileStore, RuntimeErrorCode, SettingKey, UiNode,
    UiSnapshot,
};
use rune::{Env, Runtime as RuneRuntime};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_desktop_error(
    result: Result<DesktopComposition, DesktopError>,
    context: &str,
) -> DesktopError {
    match result {
        Ok(_) => panic!("{context}: expected a structured desktop error"),
        Err(error) => error,
    }
}

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-rune-desktop-packages-{label}-{}-{counter}",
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

fn write_package(root: &Path, directory: &str, manifest: &str, entry: &str) -> PathBuf {
    let package_root = root.join(directory);
    expect_ok(
        fs::create_dir_all(package_root.join("host")),
        "create package host",
    );
    expect_ok(
        fs::write(package_root.join("app.toml"), manifest),
        "write package manifest",
    );
    expect_ok(
        fs::write(package_root.join("host").join("init.lua"), entry),
        "write package entry",
    );
    package_root
}

fn packaged_app_manifest(id: &str, title: &str, settings: &[(&str, &str, bool)]) -> String {
    let mut manifest = format!(
        r#"schema = "manifest/v1"
id = "{id}"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
ui = "ui/v1"
ui_slots = ["main"]
inject = ["desktop.service"]

[metadata]
title = "{title}"
description = "Packaged desktop test app"
"#
    );
    if !settings.is_empty() {
        manifest.push_str("\n[config]\nsettings = [\n");
        for (key, kind, required) in settings {
            manifest.push_str(&format!(
                "  {{ key = \"{key}\", kind = \"{kind}\", required = {required}, description = \"Fixture setting\" }},\n"
            ));
        }
        manifest.push_str("]\n");
    }
    manifest
}

const PACKAGED_APP_ENTRY: &str = r#"
freya.ui.view("test.desktop.app.main", { slot = "main", title = "Packaged Demo" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "title", text = "Packaged app ready" }
        }
    }
end)
freya.app.command("ready", function()
    return { ready = true }
end)
"#;

const PACKAGED_PLUGIN_MANIFEST: &str = r#"schema = "manifest/v1"
id = "test.desktop.plugin"
kind = "plugin"
version = "0.1.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
provide = ["desktop.service"]

[metadata]
title = "Packaged Plugin"
"#;

const PACKAGED_PLUGIN_ENTRY: &str = r#"
freya.ui.view("test.desktop.plugin.panel", { slot = "panel", title = "Plugin" }, function()
    return {
        type = "text",
        key = "plugin",
        text = "Plugin ready"
    }
end)
freya.context.register_service("desktop.service", function()
    return { ready = true }
end)
"#;

fn write_packaged_app_fixture(root: &Path, app_id: &str, title: &str) {
    let _ = write_package(
        root,
        "packaged-app",
        &packaged_app_manifest(app_id, title, &[("greeting.text", "string", false)]),
        PACKAGED_APP_ENTRY,
    );
    let _ = write_package(
        root,
        "packaged-plugin",
        PACKAGED_PLUGIN_MANIFEST,
        PACKAGED_PLUGIN_ENTRY,
    );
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

fn write_profile(path: &Path, profile: Profile) {
    let mut store = ProfileStore::new();
    expect_ok(
        store.create_profile(profile.clone(), &AppConfigSchemas::new()),
        "create profile",
    );
    expect_ok(store.select_profile(profile.id()), "select profile");
    expect_ok(
        ProfileFileAdapter::new(path).save(&store),
        "save profile store",
    );
}

fn wait_for_state(
    rune: &mut RuneRuntime<ShellState>,
    timeout: Duration,
    mut ready: impl FnMut(&ShellState) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let _changed = rune.frame(1.0 / 60.0);
        if ready(&rune.state) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
}

fn snapshot_has_text(snapshot: &UiSnapshot, expected: &str) -> bool {
    fn node_has_text(node: &UiNode, expected: &str) -> bool {
        match node {
            UiNode::Column { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Panel { children, .. }
            | UiNode::Scroll { children, .. } => {
                children.iter().any(|child| node_has_text(child, expected))
            }
            UiNode::Text { text, .. } => text == expected,
            UiNode::Button { label, .. } => label == expected,
            UiNode::Spacer { .. }
            | UiNode::Divider { .. }
            | UiNode::TextInput { .. }
            | UiNode::Select { .. }
            | UiNode::Checkbox { .. }
            | UiNode::Image { .. } => false,
        }
    }
    snapshot
        .views()
        .iter()
        .any(|view| node_has_text(view.tree().root(), expected))
}

fn wait_for_text(rune: &mut RuneRuntime<ShellState>, expected: &str) {
    assert!(
        wait_for_state(rune, Duration::from_secs(15), |state| {
            state.active_instance().is_some()
                && state
                    .presentation()
                    .snapshot()
                    .is_some_and(|snapshot| snapshot_has_text(snapshot, expected))
        }),
        "the launched app did not publish a snapshot containing {expected:?}"
    );
}

#[test]
fn desktop_composition_discovers_bundles_composes_launcher_and_launches_default_bundle_through_shell(
) {
    let directory = TestDirectory::new("default-bundle");
    let root = directory.path().join("bundles");
    write_packaged_app_fixture(&root, "test.desktop.app", "Packaged Demo");
    let settings = expect_ok(
        ProfileAppSettings::new(
            package_id("test.desktop.app"),
            [(
                setting_key("greeting.text"),
                HostValue::String("hello".to_owned()),
            )],
        ),
        "valid profile settings",
    );
    let profile = expect_ok(
        Profile::new(profile_id("selected"), profile_name("Selected"))
            .with_default_app(package_id("test.desktop.app"))
            .with_app_settings(settings),
        "profile with default app",
    );
    let profile_path = directory.path().join("profiles.json");
    write_profile(&profile_path, profile);

    let composition = expect_ok(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&root)
                .with_profile_path(&profile_path),
        ),
        "compose desktop from package root",
    );
    assert!(composition.provider().is_none());
    assert!(!composition.uses_builtin_demo());
    assert_eq!(composition.packages().packages().len(), 2);
    assert_eq!(composition.bundles().len(), 1);
    let bundle = &composition.bundles()[0];
    assert_eq!(bundle.app_id().as_str(), "test.desktop.app");
    assert_eq!(bundle.launcher_title(), "Packaged Demo");
    assert_eq!(bundle.plugins().len(), 1);
    assert_eq!(bundle.plugins()[0].id().as_str(), "test.desktop.plugin");
    assert_eq!(
        composition
            .default_app_bundle()
            .map(|bundle| bundle.app_id().as_str()),
        Some("test.desktop.app")
    );
    let resolved = composition.resolved_profile();
    assert_eq!(
        resolved.default_app().map(PackageId::as_str),
        Some("test.desktop.app")
    );
    assert_eq!(
        resolved.setting(
            &package_id("test.desktop.app"),
            &setting_key("greeting.text")
        ),
        Some(&HostValue::String("hello".to_owned()))
    );
    let shell_config = composition.shell_config();
    assert_eq!(shell_config.apps().len(), 1);
    assert_eq!(shell_config.apps()[0].title(), "Packaged Demo");
    assert_eq!(shell_config.apps()[0].package_id(), "test.desktop.app");
    assert_eq!(shell_config.apps()[0].plugins().len(), 1);
    assert_eq!(
        shell_config.apps()[0].plugins()[0].id().as_str(),
        "test.desktop.plugin"
    );

    let shell = expect_ok(composition.build_shell(), "build composed shell");
    let controller = shell.controller();
    let size = shell.size();
    expect_ok(
        composition.start_default_app(&shell),
        "submit default app launch",
    );
    let mut rune = shell.into_app().headless_runtime(size, Env::default());
    wait_for_text(&mut rune, "Packaged app ready");
    let snapshot = match rune.state.presentation().snapshot() {
        Some(snapshot) => snapshot.clone(),
        None => panic!("the packaged app did not publish a snapshot"),
    };
    assert!(snapshot_has_text(&snapshot, "Plugin ready"));
    assert_eq!(rune.state.apps().len(), 1);
    assert_eq!(rune.state.apps()[0].title(), "Packaged Demo");
    assert_eq!(rune.state.apps()[0].plugins().len(), 1);
    let launcher = rune.state.apps()[0].package_id();
    assert_eq!(launcher, "test.desktop.app");
    controller.shutdown();
    drop(composition);
}

#[test]
fn desktop_launcher_click_launches_discovered_bundle_and_private_plugin() {
    let directory = TestDirectory::new("launcher-click");
    let root = directory.path().join("bundles");
    write_packaged_app_fixture(&root, "test.desktop.app", "Packaged Demo");
    let composition = expect_ok(
        compose_desktop(&DesktopConfig::new().with_package_root(&root)),
        "compose desktop without default app",
    );
    assert!(composition.resolved_profile().default_app().is_none());
    assert!(composition.default_app_bundle().is_none());
    assert!(!composition.uses_builtin_demo());
    assert_eq!(composition.shell_config().apps().len(), 1);

    let shell = expect_ok(composition.build_shell(), "build composed shell");
    let controller = shell.controller();
    let size = shell.size();
    // No default app is configured, so startup enqueues no launch command.
    expect_ok(
        composition.start_default_app(&shell),
        "no automatic launch submit",
    );
    let mut rune = shell.into_app().headless_runtime(size, Env::default());
    let _changed = rune.frame(0.0);
    assert!(rune.state.active_instance().is_none());
    if let Err(error) = rune.try_click("freya-shell:launch:test.desktop.app") {
        panic!("clicking the discovered launcher entry failed: {error:?}");
    }
    wait_for_text(&mut rune, "Packaged app ready");
    let snapshot = match rune.state.presentation().snapshot() {
        Some(snapshot) => snapshot.clone(),
        None => panic!("the clicked launcher entry did not publish a snapshot"),
    };
    assert!(snapshot_has_text(&snapshot, "Plugin ready"));
    controller.shutdown();
    drop(composition);
}

#[test]
fn desktop_composition_validates_profile_settings_against_discovered_manifest_schemas() {
    let directory = TestDirectory::new("profile-schema");
    let root = directory.path().join("bundles");
    let _ = write_package(
        &root,
        "config-app",
        &packaged_app_manifest(
            "test.desktop.config-app",
            "Config App",
            &[("greeting.prefix", "string", false)],
        ),
        PACKAGED_APP_ENTRY,
    );
    let _ = write_package(
        &root,
        "config-plugin",
        PACKAGED_PLUGIN_MANIFEST,
        PACKAGED_PLUGIN_ENTRY,
    );

    let valid_settings = expect_ok(
        ProfileAppSettings::new(
            package_id("test.desktop.config-app"),
            [(
                setting_key("greeting.prefix"),
                HostValue::String("hi".to_owned()),
            )],
        ),
        "valid settings",
    );
    let valid = expect_ok(
        Profile::new(profile_id("valid"), profile_name("Valid")).with_app_settings(valid_settings),
        "valid profile",
    );
    let valid_path = directory.path().join("valid.json");
    write_profile(&valid_path, valid);
    let composition = expect_ok(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&root)
                .with_profile_path(&valid_path),
        ),
        "compose valid schema settings",
    );
    assert_eq!(
        composition.resolved_profile().setting(
            &package_id("test.desktop.config-app"),
            &setting_key("greeting.prefix")
        ),
        Some(&HostValue::String("hi".to_owned()))
    );

    let wrong_kind = expect_ok(
        ProfileAppSettings::new(
            package_id("test.desktop.config-app"),
            [(setting_key("greeting.prefix"), HostValue::Bool(true))],
        ),
        "wrong-kind settings",
    );
    let wrong_kind_profile = expect_ok(
        Profile::new(profile_id("wrong-kind"), profile_name("Wrong Kind"))
            .with_app_settings(wrong_kind),
        "wrong-kind profile",
    );
    let wrong_kind_path = directory.path().join("wrong-kind.json");
    write_profile(&wrong_kind_path, wrong_kind_profile);
    let error = expect_desktop_error(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&root)
                .with_profile_path(&wrong_kind_path),
        ),
        "wrong kind setting",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ProfileInvalid.as_str());
    assert!(matches!(&error, DesktopError::ProfileResolve(_)));
    assert!(error.to_string().contains("greeting.prefix"), "{error}");

    let unknown_key = expect_ok(
        ProfileAppSettings::new(
            package_id("test.desktop.config-app"),
            [(
                setting_key("undeclared.key"),
                HostValue::String("value".to_owned()),
            )],
        ),
        "undeclared setting",
    );
    let unknown_profile = expect_ok(
        Profile::new(profile_id("unknown-key"), profile_name("Unknown Key"))
            .with_app_settings(unknown_key),
        "unknown-key profile",
    );
    let unknown_path = directory.path().join("unknown-key.json");
    write_profile(&unknown_path, unknown_profile);
    let error = expect_desktop_error(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&root)
                .with_profile_path(&unknown_path),
        ),
        "undeclared setting",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ProfileInvalid.as_str());
    assert!(matches!(&error, DesktopError::ProfileResolve(_)));
    assert!(error.to_string().contains("undeclared.key"), "{error}");
}

#[test]
fn desktop_composition_rejects_unknown_non_app_and_broken_default_apps() {
    let empty_directory = TestDirectory::new("empty-default");
    let empty_root = empty_directory.path().join("empty-root");
    expect_ok(fs::create_dir_all(&empty_root), "create empty root");
    let unknown_profile = Profile::new(profile_id("unknown"), profile_name("Unknown"))
        .with_default_app(package_id("test.desktop.missing"));
    let unknown_path = empty_directory.path().join("unknown.json");
    write_profile(&unknown_path, unknown_profile);
    let error = expect_desktop_error(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&empty_root)
                .with_profile_path(&unknown_path),
        ),
        "unknown default app",
    );
    assert_eq!(error.code(), RuntimeErrorCode::PackageNotFound.as_str());
    assert!(matches!(&error, DesktopError::DefaultApp(_)));
    assert!(
        error.to_string().contains("test.desktop.missing"),
        "{error}"
    );
    assert!(std::error::Error::source(&error).is_some());

    let plugin_directory = TestDirectory::new("plugin-default");
    let plugin_root = plugin_directory.path().join("bundles");
    let _ = write_package(
        &plugin_root,
        "plugin",
        PACKAGED_PLUGIN_MANIFEST,
        PACKAGED_PLUGIN_ENTRY,
    );
    let plugin_profile = Profile::new(profile_id("plugin"), profile_name("Plugin"))
        .with_default_app(package_id("test.desktop.plugin"));
    let plugin_path = plugin_directory.path().join("plugin.json");
    write_profile(&plugin_path, plugin_profile);
    let error = expect_desktop_error(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&plugin_root)
                .with_profile_path(&plugin_path),
        ),
        "plugin default app",
    );
    assert_eq!(
        error.code(),
        RuntimeErrorCode::PackageNotLaunchable.as_str()
    );
    assert!(matches!(&error, DesktopError::DefaultApp(_)));
    assert!(error.to_string().contains("plugin"), "{error}");

    let bad_directory = TestDirectory::new("bad-default");
    let bad_root = bad_directory.path().join("bundles");
    let _ = write_package(
        &bad_root,
        "malformed",
        "schema = \"manifest/v1\"\nunknown = true\n",
        "return {}\n",
    );
    let error = expect_desktop_error(
        compose_desktop(&DesktopConfig::new().with_package_root(&bad_root)),
        "malformed package",
    );
    assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid.as_str());
    assert!(matches!(&error, DesktopError::PackageDiscovery(_)));
    assert!(std::error::Error::source(&error).is_some());

    let missing_directory = TestDirectory::new("missing-root");
    let error = expect_desktop_error(
        compose_desktop(
            &DesktopConfig::new().with_package_root(missing_directory.path().join("missing")),
        ),
        "missing package root",
    );
    assert_eq!(error.code(), RuntimeErrorCode::PackageRootInvalid.as_str());
    assert!(matches!(&error, DesktopError::PackageDiscovery(_)));
    assert_eq!(error.exit_code(), desktop::EXIT_CODE_STARTUP_FAILURE);

    let broken_directory = TestDirectory::new("broken-bundle");
    let broken_root = broken_directory.path().join("bundles");
    let _ = write_package(
        &broken_root,
        "broken",
        r#"schema = "manifest/v1"
id = "test.desktop.broken"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
inject = ["missing.service"]
"#,
        PACKAGED_APP_ENTRY,
    );
    let error = expect_desktop_error(
        compose_desktop(&DesktopConfig::new().with_package_root(&broken_root)),
        "broken bundle",
    );
    assert_eq!(
        error.code(),
        RuntimeErrorCode::PackageBundleInvalid.as_str()
    );
    assert!(matches!(&error, DesktopError::PackageBundle(_)));
    assert!(error.to_string().contains("missing.service"), "{error}");

    let cross_app_directory = TestDirectory::new("cross-app-default");
    let cross_root = cross_app_directory.path().join("bundles");
    let _ = write_package(
        &cross_root,
        "app-a",
        r#"schema = "manifest/v1"
id = "test.desktop.app-a"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
inject = ["shared.service"]
"#,
        PACKAGED_APP_ENTRY,
    );
    let _ = write_package(
        &cross_root,
        "app-b",
        r#"schema = "manifest/v1"
id = "test.desktop.app-b"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
provide = ["shared.service"]
"#,
        PACKAGED_APP_ENTRY,
    );
    let cross_profile = Profile::new(profile_id("cross"), profile_name("Cross"))
        .with_default_app(package_id("test.desktop.app-a"));
    let cross_path = cross_app_directory.path().join("cross.json");
    write_profile(&cross_path, cross_profile);
    let error = expect_desktop_error(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(&cross_root)
                .with_profile_path(&cross_path),
        ),
        "cross-app bundle",
    );
    assert_eq!(
        error.code(),
        RuntimeErrorCode::PackageBundleInvalid.as_str()
    );
    assert!(matches!(&error, DesktopError::PackageBundle(_)));
    assert!(
        error.to_string().contains("exactly one app package"),
        "{error}"
    );
}

#[test]
fn desktop_composition_keeps_builtin_demo_fallback_when_no_packaged_app_is_discovered() {
    let directory = TestDirectory::new("builtin-fallback");
    let empty_root = directory.path().join("empty-root");
    expect_ok(fs::create_dir_all(&empty_root), "create empty package root");
    let composition = expect_ok(
        compose_desktop(&DesktopConfig::new().with_package_root(&empty_root)),
        "compose with no packaged apps",
    );
    assert!(composition.uses_builtin_demo());
    assert!(composition.packages().is_empty());
    assert!(composition.bundles().is_empty());
    assert!(composition.default_app_bundle().is_none());
    assert_eq!(composition.shell_config().apps().len(), 1);
    assert_eq!(
        composition.shell_config().apps()[0].package_id(),
        BUILTIN_DEMO_APP_ID
    );

    let shell = expect_ok(composition.build_shell(), "build fallback shell");
    let controller = shell.controller();
    let size = shell.size();
    expect_ok(
        composition.start_default_app(&shell),
        "submit builtin fallback launch",
    );
    let mut rune = shell.into_app().headless_runtime(size, Env::default());
    wait_for_text(&mut rune, "Clicks: 0");
    let snapshot = match rune.state.presentation().snapshot() {
        Some(snapshot) => snapshot.clone(),
        None => panic!("the fallback demo did not publish a snapshot"),
    };
    assert_eq!(snapshot.views().len(), 1);
    assert_eq!(
        snapshot.views()[0].contribution_id().as_str(),
        BUILTIN_DEMO_VIEW_ID
    );
    controller.shutdown();
    drop(composition);
}
