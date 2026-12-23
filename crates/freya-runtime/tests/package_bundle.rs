//! Launchable app bundle assembly over discovered packages.
//!
//! These tests assert deterministic provider-before-dependent plugin
//! resolution, optional requirements that never pull packages, one bundle per
//! discovered app, and fail-closed rejection of missing or ambiguous
//! providers, app-to-app dependencies, skill providers, dependency cycles and
//! plugin/skill launch attempts.

use std::fmt;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use freya_runtime::{
    discover_packages, HostValue, PackageId, PackageKind, Runtime, RuntimeError, RuntimeErrorCode,
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_err<T>(result: Result<T, RuntimeError>) -> RuntimeError {
    match result {
        Ok(_) => panic!("expected a structured runtime error"),
        Err(error) => error,
    }
}

fn expect_package_err<T: fmt::Debug>(
    result: Result<T, RuntimeError>,
    code: RuntimeErrorCode,
) -> RuntimeError {
    let error = expect_err(result);
    assert_eq!(error.code(), code, "unexpected error: {error}");
    assert!(
        !error.message().is_empty(),
        "error message must not be empty"
    );
    error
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

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-package-bundle-{label}-{}-{counter}",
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

fn quote_list(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| format!("\"{value}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

fn manifest(
    kind: &str,
    id: &str,
    title: &str,
    provides: &[&str],
    requires: &[&str],
    optional: &[&str],
) -> String {
    let mut source = format!(
        "schema = \"manifest/v1\"\nid = \"{id}\"\nkind = \"{kind}\"\nversion = \"1.0.0\"\napi_version = 1\nengine = \"lua5.4\"\nentry = \"host/init.lua\"\n"
    );
    if !provides.is_empty() {
        source.push_str(&format!("provide = [{}]\n", quote_list(provides)));
    }
    if !requires.is_empty() {
        source.push_str(&format!("inject = [{}]\n", quote_list(requires)));
    }
    if !optional.is_empty() {
        source.push_str(&format!("optional_inject = [{}]\n", quote_list(optional)));
    }
    source.push_str(&format!("\n[metadata]\ntitle = \"{title}\"\n"));
    source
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

fn package_id(value: &str) -> PackageId {
    expect_ok(PackageId::new(value), "valid package id")
}

#[test]
fn bundle_assembles_app_with_transitive_private_plugins_in_provider_before_dependent_order() {
    let directory = TestDirectory::new("resolve");
    let root = directory.path().join("packages");
    let _app = write_package(
        &root,
        "app",
        &manifest(
            "app",
            "test.bundle.app",
            "Bundle App",
            &[],
            &["svc.one"],
            &["svc.optional"],
        ),
        r#"
freya.ui.view("test.bundle.app.main", { slot = "main", title = "Bundle App" }, function()
    return { type = "text", key = "ready", text = "bundle ready" }
end)
freya.app.command("probe", function()
    return { ready = true }
end)
"#,
    );
    let _dependent = write_package(
        &root,
        "a-dependent",
        &manifest(
            "plugin",
            "test.bundle.a-one",
            "One",
            &["svc.one"],
            &["svc.two"],
            &[],
        ),
        r#"
freya.ui.view("test.bundle.a-one.panel", { slot = "panel", title = "One" }, function()
    return { type = "text", key = "one", text = "plugin one" }
end)
freya.context.register_service("svc.one", function() return { one = true } end)
"#,
    );
    let _provider = write_package(
        &root,
        "z-provider",
        &manifest("plugin", "test.bundle.z-two", "Two", &["svc.two"], &[], &[]),
        r#"freya.context.register_service("svc.two", function() return { two = true } end)"#,
    );
    let _unused = write_package(
        &root,
        "unused",
        &manifest(
            "plugin",
            "test.bundle.unused",
            "Unused",
            &["svc.unused"],
            &[],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _optional = write_package(
        &root,
        "optional",
        &manifest(
            "plugin",
            "test.bundle.optional",
            "Optional",
            &["svc.optional"],
            &[],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );

    let discovered = expect_ok(discover_packages(&[root]), "discover bundle packages");
    let bundle = expect_ok(
        discovered.assemble_bundle(&package_id("test.bundle.app")),
        "assemble bundle",
    );
    assert_eq!(bundle.app_id().as_str(), "test.bundle.app");
    assert_eq!(bundle.launcher_title(), "Bundle App");
    assert_eq!(bundle.app().kind(), PackageKind::App);
    let plugin_ids: Vec<&str> = bundle
        .plugins()
        .iter()
        .map(|plugin| plugin.id().as_str())
        .collect();
    assert_eq!(
        plugin_ids,
        vec!["test.bundle.z-two", "test.bundle.a-one"],
        "providers must be ordered before dependents regardless of package id order"
    );
    assert!(
        !plugin_ids.contains(&"test.bundle.unused"),
        "unrequired plugins must not join the bundle"
    );
    assert!(
        !plugin_ids.contains(&"test.bundle.optional"),
        "optional requirements must never pull packages into a bundle"
    );
    assert_eq!(
        bundle
            .app_package()
            .optional_requires()
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>(),
        vec!["svc.optional"]
    );

    let runtime = Runtime::without_provider();
    let (app, plugins) = bundle.launch_packages();
    let instance = expect_ok(
        block_on(runtime.start_app(app, plugins)),
        "start assembled bundle",
    );
    let snapshot = expect_ok(runtime.ui_snapshot(&instance), "read bundle snapshot");
    let contributions: Vec<&str> = snapshot
        .views()
        .iter()
        .map(|view| view.contribution_id().as_str())
        .collect();
    assert!(
        contributions.contains(&"test.bundle.app.main"),
        "{contributions:?}"
    );
    assert!(
        contributions.contains(&"test.bundle.a-one.panel"),
        "{contributions:?}"
    );
    let outcome = expect_ok(
        block_on(runtime.run(&instance, "probe", HostValue::Null)),
        "run app probe",
    );
    assert_eq!(outcome.value().get("ready"), Some(&HostValue::Bool(true)));
    let report = expect_ok(block_on(runtime.stop_app(&instance)), "stop bundle app");
    assert!(report.scope_closed());
}

#[test]
fn app_bundles_returns_one_bundle_per_discovered_app_in_sorted_order() {
    let directory = TestDirectory::new("multiple-apps");
    let root = directory.path().join("packages");
    let _shared = write_package(
        &root,
        "shared",
        &manifest(
            "plugin",
            "test.bundle.shared",
            "Shared",
            &["svc.shared"],
            &[],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _app_b = write_package(
        &root,
        "b-app",
        &manifest(
            "app",
            "test.bundle.b-app",
            "B App",
            &[],
            &["svc.shared"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _app_a = write_package(
        &root,
        "a-app",
        &manifest(
            "app",
            "test.bundle.a-app",
            "A App",
            &[],
            &["svc.shared"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _skill = write_package(
        &root,
        "skill",
        &manifest("skill", "test.bundle.skill", "Skill", &[], &[], &[]),
        "local value = 1\nreturn value\n",
    );

    let discovered = expect_ok(discover_packages(&[root]), "discover multiple apps");
    let bundles = expect_ok(discovered.app_bundles(), "assemble all app bundles");
    let app_ids: Vec<&str> = bundles
        .iter()
        .map(|bundle| bundle.app_id().as_str())
        .collect();
    assert_eq!(app_ids, vec!["test.bundle.a-app", "test.bundle.b-app"]);
    for bundle in &bundles {
        assert_eq!(bundle.plugins().len(), 1);
        assert_eq!(bundle.plugins()[0].id().as_str(), "test.bundle.shared");
    }

    let plugin_error = expect_package_err(
        discovered.assemble_bundle(&package_id("test.bundle.shared")),
        RuntimeErrorCode::PackageNotLaunchable,
    );
    assert!(plugin_error.message().contains("plugin"), "{plugin_error}");
    let skill_error = expect_package_err(
        discovered.assemble_bundle(&package_id("test.bundle.skill")),
        RuntimeErrorCode::PackageNotLaunchable,
    );
    assert!(skill_error.message().contains("skill"), "{skill_error}");
    let missing_error = expect_package_err(
        discovered.assemble_bundle(&package_id("test.bundle.unknown")),
        RuntimeErrorCode::PackageNotFound,
    );
    assert!(
        missing_error.message().contains("test.bundle.unknown"),
        "{missing_error}"
    );
}

#[test]
fn bundle_rejects_missing_and_ambiguous_service_providers() {
    let missing_directory = TestDirectory::new("missing-provider");
    let missing_root = missing_directory.path().join("packages");
    let _app = write_package(
        &missing_root,
        "app",
        &manifest(
            "app",
            "test.bundle.missing",
            "Missing",
            &[],
            &["svc.missing"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let discovered = expect_ok(
        discover_packages(&[missing_root]),
        "discover missing provider",
    );
    let error = expect_package_err(
        discovered.assemble_bundle(&package_id("test.bundle.missing")),
        RuntimeErrorCode::PackageBundleInvalid,
    );
    assert!(error.message().contains("svc.missing"), "{error}");
    assert!(error.message().contains("no discovered package"), "{error}");

    let ambiguous_directory = TestDirectory::new("ambiguous-provider");
    let ambiguous_root = ambiguous_directory.path().join("packages");
    let _app = write_package(
        &ambiguous_root,
        "app",
        &manifest(
            "app",
            "test.bundle.ambiguous",
            "Ambiguous",
            &[],
            &["svc.shared"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _left = write_package(
        &ambiguous_root,
        "left",
        &manifest(
            "plugin",
            "test.bundle.left",
            "Left",
            &["svc.shared"],
            &[],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _right = write_package(
        &ambiguous_root,
        "right",
        &manifest(
            "plugin",
            "test.bundle.right",
            "Right",
            &["svc.shared"],
            &[],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let discovered = expect_ok(
        discover_packages(&[ambiguous_root]),
        "discover ambiguous provider",
    );
    let error = expect_package_err(
        discovered.assemble_bundle(&package_id("test.bundle.ambiguous")),
        RuntimeErrorCode::PackageBundleInvalid,
    );
    assert!(
        error.message().contains("multiple discovered providers"),
        "{error}"
    );
    assert!(error.message().contains("test.bundle.left"), "{error}");
    assert!(error.message().contains("test.bundle.right"), "{error}");
}

#[test]
fn bundle_rejects_required_service_dependency_cycles() {
    let directory = TestDirectory::new("cycles");
    let root = directory.path().join("packages");
    let _app = write_package(
        &root,
        "app",
        &manifest("app", "test.bundle.cycle", "Cycle", &[], &["svc.one"], &[]),
        "local value = 1\nreturn value\n",
    );
    let _one = write_package(
        &root,
        "one",
        &manifest(
            "plugin",
            "test.bundle.one",
            "One",
            &["svc.one"],
            &["svc.two"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _two = write_package(
        &root,
        "two",
        &manifest(
            "plugin",
            "test.bundle.two",
            "Two",
            &["svc.two"],
            &["svc.one"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let discovered = expect_ok(discover_packages(&[root]), "discover cycle packages");
    let error = expect_package_err(
        discovered.assemble_bundle(&package_id("test.bundle.cycle")),
        RuntimeErrorCode::PackageBundleInvalid,
    );
    assert!(error.message().contains("cycle"), "{error}");
    assert!(error.message().contains("test.bundle.cycle"), "{error}");

    let mutual_directory = TestDirectory::new("app-plugin-cycle");
    let mutual_root = mutual_directory.path().join("packages");
    let _app = write_package(
        &mutual_root,
        "app",
        &manifest(
            "app",
            "test.bundle.mutual",
            "Mutual",
            &["svc.app"],
            &["svc.plugin"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _plugin = write_package(
        &mutual_root,
        "plugin",
        &manifest(
            "plugin",
            "test.bundle.plugin",
            "Plugin",
            &["svc.plugin"],
            &["svc.app"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let discovered = expect_ok(discover_packages(&[mutual_root]), "discover mutual cycle");
    let error = expect_package_err(
        discovered.assemble_bundle(&package_id("test.bundle.mutual")),
        RuntimeErrorCode::PackageBundleInvalid,
    );
    assert!(error.message().contains("cycle"), "{error}");
}

#[test]
fn bundle_rejects_cross_app_dependencies_and_skill_providers() {
    let directory = TestDirectory::new("cross-kind");
    let root = directory.path().join("packages");
    let _app_a = write_package(
        &root,
        "app-a",
        &manifest(
            "app",
            "test.bundle.app-a",
            "App A",
            &[],
            &["svc.app-b"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _app_b = write_package(
        &root,
        "app-b",
        &manifest(
            "app",
            "test.bundle.app-b",
            "App B",
            &["svc.app-b"],
            &[],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _app_skill = write_package(
        &root,
        "app-skill",
        &manifest(
            "app",
            "test.bundle.app-skill",
            "App Skill",
            &[],
            &["svc.skill"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let _skill = write_package(
        &root,
        "skill",
        &manifest(
            "skill",
            "test.bundle.skill-provider",
            "Skill Provider",
            &["svc.skill"],
            &[],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let discovered = expect_ok(discover_packages(&[root]), "discover cross-kind packages");
    let app_error = expect_package_err(
        discovered.assemble_bundle(&package_id("test.bundle.app-a")),
        RuntimeErrorCode::PackageBundleInvalid,
    );
    assert!(
        app_error.message().contains("exactly one app package"),
        "{app_error}"
    );
    assert!(
        app_error.message().contains("test.bundle.app-b"),
        "{app_error}"
    );
    let skill_error = expect_package_err(
        discovered.assemble_bundle(&package_id("test.bundle.app-skill")),
        RuntimeErrorCode::PackageNotLaunchable,
    );
    assert!(
        skill_error.message().contains("skill package"),
        "{skill_error}"
    );
    assert!(
        skill_error.message().contains("metadata-only"),
        "{skill_error}"
    );

    // The broken skill-provider app also makes the all-bundles helper fail
    // closed instead of silently skipping it.
    let bundles_error = expect_package_err(
        discovered.app_bundles(),
        RuntimeErrorCode::PackageBundleInvalid,
    );
    assert!(
        bundles_error.message().contains("exactly one app package"),
        "{bundles_error}"
    );
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

#[test]
fn builtin_bundles_assemble_chat_with_default_loop_and_independent_automation_app() {
    let bundles_root = workspace_root().join("bundles");
    let discovered = expect_ok(
        discover_packages(&[bundles_root]),
        "discover built-in bundles",
    );
    let chat_id = package_id("freya.chat");
    let chat = discovered
        .get(&chat_id)
        .unwrap_or_else(|| panic!("the built-in freya.chat app must be discovered"));
    assert_eq!(chat.kind(), PackageKind::App);
    assert_eq!(chat.launcher_title(), "Freya Chat");
    let loop_id = package_id("freya.default-loop");
    let default_loop = discovered
        .get(&loop_id)
        .unwrap_or_else(|| panic!("the built-in freya.default-loop plugin must be discovered"));
    assert_eq!(default_loop.kind(), PackageKind::Plugin);
    assert!(default_loop
        .manifest()
        .provides()
        .iter()
        .any(|service| service.as_str() == "freya.default_loop"));
    let subagent_id = package_id("freya.subagent");
    let subagent = discovered
        .get(&subagent_id)
        .unwrap_or_else(|| panic!("the built-in freya.subagent plugin must be discovered"));
    assert_eq!(subagent.kind(), PackageKind::Plugin);
    assert!(subagent
        .manifest()
        .provides()
        .iter()
        .any(|service| service.as_str() == "freya.subagent"));
    assert!(subagent
        .manifest()
        .requires()
        .iter()
        .any(|service| service.as_str() == "freya.default_loop"));
    let plugin_error = expect_package_err(
        discovered.assemble_bundle(&subagent_id),
        RuntimeErrorCode::PackageNotLaunchable,
    );
    assert!(plugin_error.message().contains("plugin"), "{plugin_error}");

    let bundle = expect_ok(
        discovered.assemble_bundle(&chat_id),
        "assemble built-in chat bundle",
    );
    assert_eq!(bundle.app_id().as_str(), "freya.chat");
    assert_eq!(bundle.launcher_title(), "Freya Chat");
    let plugin_ids: Vec<&str> = bundle
        .plugins()
        .iter()
        .map(|plugin| plugin.id().as_str())
        .collect();
    assert_eq!(plugin_ids, vec!["freya.default-loop"]);
    let (app, plugins) = bundle.launch_packages();
    assert_eq!(app.id().as_str(), "freya.chat");
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0].id().as_str(), "freya.default-loop");
    let all_bundles = expect_ok(discovered.app_bundles(), "assemble all built-in bundles");
    assert_eq!(all_bundles.len(), 2);
    let bundle_ids: Vec<&str> = all_bundles
        .iter()
        .map(|bundle| bundle.app_id().as_str())
        .collect();
    assert_eq!(bundle_ids, vec!["freya.automation", "freya.chat"]);
    let automation = all_bundles
        .iter()
        .find(|bundle| bundle.app_id().as_str() == "freya.automation")
        .unwrap_or_else(|| panic!("the built-in freya.automation bundle must be assembled"));
    assert_eq!(automation.launcher_title(), "Freya Automation");
    assert!(
        automation.plugins().is_empty(),
        "the second reference app must assemble without a private plugin"
    );
    let automation_id = package_id("freya.automation");
    let automation_package = discovered
        .get(&automation_id)
        .unwrap_or_else(|| panic!("the built-in freya.automation app must be discovered"));
    assert_eq!(automation_package.kind(), PackageKind::App);
    assert_eq!(automation_package.launcher_title(), "Freya Automation");
    assert!(automation_package.manifest().requires().is_empty());
    let automation_bundle = expect_ok(
        discovered.assemble_bundle(&automation_id),
        "assemble built-in automation bundle",
    );
    assert_eq!(automation_bundle.app_id().as_str(), "freya.automation");
    assert_eq!(automation_bundle.plugins().len(), 0);
    let (automation_app, automation_plugins) = automation_bundle.launch_packages();
    assert_eq!(automation_app.id().as_str(), "freya.automation");
    assert!(automation_plugins.is_empty());
    let chat_bundle = all_bundles
        .iter()
        .find(|bundle| bundle.app_id().as_str() == "freya.chat")
        .unwrap_or_else(|| panic!("the built-in freya.chat bundle must be assembled"));
    let chat_plugin_ids: Vec<&str> = chat_bundle
        .plugins()
        .iter()
        .map(|plugin| plugin.id().as_str())
        .collect();
    assert_eq!(chat_plugin_ids, vec!["freya.default-loop"]);
}

#[test]
fn app_requiring_the_builtin_subagent_service_resolves_default_loop_before_subagent() {
    let directory = TestDirectory::new("subagent-dependency");
    let root = directory.path().join("packages");
    let _app = write_package(
        &root,
        "subagent-app",
        &manifest(
            "app",
            "test.bundle.subagent-app",
            "Subagent App",
            &[],
            &["freya.subagent"],
            &[],
        ),
        "local value = 1\nreturn value\n",
    );
    let bundles_root = workspace_root().join("bundles");
    let discovered = expect_ok(
        discover_packages(&[bundles_root, root]),
        "discover built-in and fixture packages",
    );
    let bundle = expect_ok(
        discovered.assemble_bundle(&package_id("test.bundle.subagent-app")),
        "assemble subagent app bundle",
    );
    let plugin_ids: Vec<&str> = bundle
        .plugins()
        .iter()
        .map(|plugin| plugin.id().as_str())
        .collect();
    assert_eq!(
        plugin_ids,
        vec!["freya.default-loop", "freya.subagent"],
        "bundle assembly must mount the default-loop provider before the dependent subagent plugin"
    );
    let all_bundles = expect_ok(
        discovered.app_bundles(),
        "assemble all discovered app bundles",
    );
    let app_ids: Vec<&str> = all_bundles
        .iter()
        .map(|bundle| bundle.app_id().as_str())
        .collect();
    assert_eq!(
        app_ids,
        vec!["freya.automation", "freya.chat", "test.bundle.subagent-app"],
        "the subagent plugin must not register an app bundle of its own"
    );
}
