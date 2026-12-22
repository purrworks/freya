//! Package discovery, manifest-to-LuaPackage binding and kind launch rules.
//!
//! These tests drive the public `freya_runtime::package` discovery APIs with
//! deterministic temporary package roots. They assert deterministic owned
//! results, canonical roots and confined entries, package-root module
//! confinement, fail-closed layout/manifest/duplicate/symlink/stray-file/hidden
//! entry/shared tree-bound errors, manifest binding without code execution,
//! capability declarations that never grant authority and non-launchable
//! plugin and skill packages.

mod support;

use std::fmt;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use freya_kernel::PluginFactory;
use freya_lua_host::{LuaHost, PackageSource, RealmTrustMode};
use freya_runtime::{
    discover_packages, discover_repository_packages, repository_package_roots,
    CapabilityDeclaration, CapabilityRequest, LuaPackage, LuaPluginFactory, PackageId,
    PackageInstallLimits, PackageKind, PackageManifest, Runtime, RuntimeError, RuntimeErrorCode,
    StorageScope,
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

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

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_err<T>(result: Result<T, RuntimeError>) -> RuntimeError {
    support::expect_err(result)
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

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-package-discovery-{label}-{}-{counter}",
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

fn app_manifest(id: &str, title: &str) -> String {
    format!(
        r#"schema = "manifest/v1"
id = "{id}"
kind = "app"
version = "1.2.3"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
ui = "ui/v1"
ui_slots = ["main", "status"]
inject = ["test.service"]
optional_inject = ["test.telemetry"]

[capabilities]
storage = "app"
model = true

[execution]
instances = "single"
background = false

[metadata]
title = "{title}"
description = "Discovery fixture app"

[declarations]
commands = [{{ name = "alpha.ready", description = "Ready" }}]

[config]
settings = [
  {{ key = "greeting.prefix", kind = "string", required = false, description = "Greeting prefix" }},
]
"#
    )
}

fn plugin_manifest(id: &str, title: &str) -> String {
    format!(
        r#"schema = "manifest/v1"
id = "{id}"
kind = "plugin"
version = "0.4.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
provide = ["test.service"]

[execution]
background = true

[metadata]
title = "{title}"
description = "Discovery fixture plugin"
"#
    )
}

fn skill_manifest(id: &str, title: &str) -> String {
    format!(
        r#"schema = "manifest/v1"
id = "{id}"
kind = "skill"
version = "0.1.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"

[metadata]
title = "{title}"
description = "Discovery fixture skill"
"#
    )
}

const ENTRY_THAT_MUST_NOT_EXECUTE: &str = r#"
error("package code must not execute during discovery or binding")
"#;

#[test]
fn discovery_returns_owned_packages_sorted_with_bound_manifest_data_and_canonical_paths() {
    let directory = TestDirectory::new("sorted");
    let root = directory.path().join("packages");
    expect_ok(fs::create_dir_all(&root), "create package root");
    expect_ok(
        fs::write(root.join("README.md"), "# Fixture packages\n"),
        "write root README",
    );
    expect_ok(
        fs::write(root.join(".hidden"), "ignored"),
        "write hidden file",
    );
    let alpha_root = write_package(
        &root,
        "zeta-first-on-disk",
        &app_manifest("freya.test.alpha-app", "Alpha Test App"),
        ENTRY_THAT_MUST_NOT_EXECUTE,
    );
    let plugin_root = write_package(
        &root,
        "alpha-second-on-disk",
        &plugin_manifest("freya.test.zeta-plugin", "Zeta Plugin"),
        "local value = 1\nreturn value\n",
    );

    let discovered = expect_ok(
        discover_packages(std::slice::from_ref(&root)),
        "discover packages",
    );
    let canonical_root = expect_ok(fs::canonicalize(&root), "canonical package root");
    assert_eq!(discovered.roots(), std::slice::from_ref(&canonical_root));
    assert_eq!(discovered.packages().len(), 2);
    let ids: Vec<&str> = discovered
        .packages()
        .iter()
        .map(|package| package.id().as_str())
        .collect();
    assert_eq!(ids, vec!["freya.test.alpha-app", "freya.test.zeta-plugin"]);

    let alpha = match discovered.get(&expect_ok(
        PackageId::new("freya.test.alpha-app"),
        "alpha id",
    )) {
        Some(package) => package,
        None => panic!("the discovered catalog must contain the alpha app"),
    };
    assert_eq!(alpha.kind(), PackageKind::App);
    assert_eq!(alpha.launcher_title(), "Alpha Test App");
    assert_eq!(
        alpha.package_root(),
        expect_ok(fs::canonicalize(&alpha_root), "canonical alpha root")
    );
    assert_eq!(
        alpha.entry().as_path(),
        expect_ok(
            fs::canonicalize(alpha_root.join("host").join("init.lua")),
            "canonical alpha entry"
        )
    );
    assert_eq!(alpha.manifest().package_version().as_str(), "1.2.3");
    assert_eq!(alpha.manifest().config().settings().len(), 1);
    assert!(alpha.manifest().ui().is_some());
    assert_eq!(
        alpha.manifest().metadata().description(),
        Some("Discovery fixture app")
    );

    let lua_package = alpha.lua_package();
    assert_eq!(lua_package.id().as_str(), "freya.test.alpha-app");
    assert_eq!(lua_package.version().as_str(), "1.2.3");
    assert_eq!(lua_package.kind(), Some(PackageKind::App));
    assert_eq!(lua_package.manifest(), Some(alpha.manifest()));
    assert_eq!(lua_package.trust_mode(), RealmTrustMode::AppManaged);
    let provides: Vec<&str> = lua_package
        .provides()
        .iter()
        .map(|name| name.as_str())
        .collect();
    let requires: Vec<&str> = lua_package
        .requires()
        .iter()
        .map(|name| name.as_str())
        .collect();
    let optional: Vec<&str> = lua_package
        .optional_requires()
        .iter()
        .map(|name| name.as_str())
        .collect();
    assert!(provides.is_empty());
    assert_eq!(requires, vec!["test.service"]);
    assert_eq!(optional, vec!["test.telemetry"]);
    match lua_package.source() {
        PackageSource::File { path, module_root } => {
            assert_eq!(path, alpha.entry().as_path());
            assert_eq!(module_root.as_deref(), Some(alpha.package_root()));
        }
        other => panic!("a manifest-bound package must use a file source, got {other:?}"),
    }

    let plugin = match discovered.get(&expect_ok(
        PackageId::new("freya.test.zeta-plugin"),
        "plugin id",
    )) {
        Some(package) => package,
        None => panic!("the discovered catalog must contain the plugin"),
    };
    assert_eq!(plugin.kind(), PackageKind::Plugin);
    assert_eq!(
        plugin.package_root(),
        expect_ok(fs::canonicalize(&plugin_root), "canonical plugin root")
    );
    assert_eq!(plugin.launcher_title(), "Zeta Plugin");
    let plugin_provides: Vec<&str> = plugin
        .lua_package()
        .provides()
        .iter()
        .map(|name| name.as_str())
        .collect();
    assert_eq!(plugin_provides, vec!["test.service"]);
    assert_eq!(
        plugin.lua_package().trust_mode(),
        RealmTrustMode::AppManaged
    );

    let repeated = expect_ok(
        discover_packages(std::slice::from_ref(&root)),
        "discover packages again",
    );
    assert_eq!(repeated.packages().len(), discovered.packages().len());
    for (left, right) in repeated.packages().iter().zip(discovered.packages()) {
        assert_eq!(left.id(), right.id());
        assert_eq!(left.package_root(), right.package_root());
        assert_eq!(left.entry(), right.entry());
        assert_eq!(left.manifest(), right.manifest());
    }
}

#[test]
fn repository_discovery_scans_bundles_plugins_and_skills_in_order_and_allows_empty_roots() {
    let empty = TestDirectory::new("empty-scan");
    let empty_packages = expect_ok(discover_packages(&[]), "empty root list");
    assert!(empty_packages.is_empty());
    assert!(empty_packages.roots().is_empty());
    let empty_root = empty.path().join("packages");
    expect_ok(fs::create_dir_all(&empty_root), "create empty package root");
    let discovered_empty = expect_ok(discover_packages(&[empty_root]), "empty root scan");
    assert!(discovered_empty.is_empty());
    assert_eq!(discovered_empty.roots().len(), 1);

    let repository = TestDirectory::new("repository");
    let roots = repository_package_roots(repository.path());
    for root in &roots {
        expect_ok(fs::create_dir_all(root), "create repository package root");
        expect_ok(
            fs::write(root.join("README.md"), "# Root\n"),
            "write root README",
        );
    }
    let _app = write_package(
        &roots[0],
        "alpha-app",
        &app_manifest("freya.test.alpha-app", "Alpha"),
        ENTRY_THAT_MUST_NOT_EXECUTE,
    );
    let _plugin = write_package(
        &roots[1],
        "zeta-plugin",
        &plugin_manifest("freya.test.zeta-plugin", "Zeta"),
        "local value = 1\nreturn value\n",
    );
    let _skill = write_package(
        &roots[2],
        "sample-skill",
        &skill_manifest("freya.test.skill", "Skill"),
        "local value = 1\nreturn value\n",
    );
    let discovered = expect_ok(
        discover_repository_packages(repository.path()),
        "repository discovery",
    );
    assert_eq!(discovered.roots().len(), 3);
    let ids: Vec<&str> = discovered
        .packages()
        .iter()
        .map(|package| package.id().as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "freya.test.alpha-app",
            "freya.test.skill",
            "freya.test.zeta-plugin"
        ]
    );
    let skill = match discovered.get(&expect_ok(PackageId::new("freya.test.skill"), "skill id")) {
        Some(package) => package,
        None => panic!("the skill package must be discoverable metadata"),
    };
    assert_eq!(skill.kind(), PackageKind::Skill);
    assert_eq!(skill.lua_package().kind(), Some(PackageKind::Skill));
    assert_eq!(skill.lua_package().trust_mode(), RealmTrustMode::AppManaged);
}

#[test]
fn discovery_rejects_missing_nondirectory_and_symlink_package_roots() {
    let directory = TestDirectory::new("bad-roots");
    let missing = directory.path().join("missing");
    let error = expect_package_err(
        discover_packages(&[missing]),
        RuntimeErrorCode::PackageRootInvalid,
    );
    assert!(error.message().contains("unavailable"), "{error}");

    let file_root = directory.path().join("file-root");
    expect_ok(fs::write(&file_root, "not a directory"), "write file root");
    let error = expect_package_err(
        discover_packages(&[file_root]),
        RuntimeErrorCode::PackageRootInvalid,
    );
    assert!(error.message().contains("not a directory"), "{error}");
}

#[cfg(unix)]
#[test]
fn discovery_rejects_symlink_roots_package_directories_and_nested_symlinks() {
    use std::os::unix::fs::symlink;

    let directory = TestDirectory::new("symlinks");
    let real = directory.path().join("real");
    expect_ok(fs::create_dir_all(&real), "create real dir");
    let linked_root = directory.path().join("linked-root");
    expect_ok(symlink(&real, &linked_root), "symlink package root");
    let error = expect_package_err(
        discover_packages(&[linked_root]),
        RuntimeErrorCode::PackageRootInvalid,
    );
    assert!(error.message().contains("symlink"), "{error}");

    let root = directory.path().join("packages");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let outside = directory.path().join("outside");
    expect_ok(fs::create_dir_all(&outside), "create outside dir");
    expect_ok(
        symlink(&outside, root.join("linked-package")),
        "symlink package directory",
    );
    let error = expect_package_err(
        discover_packages(&[root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(error.message().contains("symlink"), "{error}");

    let internal_root = directory.path().join("internal-root");
    expect_ok(fs::create_dir_all(&internal_root), "create internal root");
    let package = write_package(
        &internal_root,
        "alpha",
        &app_manifest("freya.test.alpha", "Alpha"),
        "return {}\n",
    );
    expect_ok(
        symlink(
            package.join("host").join("init.lua"),
            package.join("host").join("alias.lua"),
        ),
        "symlink internal module",
    );
    let error = expect_package_err(
        discover_packages(&[internal_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(error.message().contains("symlink"), "{error}");

    let escape_root = directory.path().join("escape-root");
    expect_ok(fs::create_dir_all(&escape_root), "create escape root");
    let outside_entry = outside.join("escape.lua");
    expect_ok(
        fs::write(&outside_entry, "return {}\n"),
        "write outside entry",
    );
    let escaping = escape_root.join("escaping");
    expect_ok(
        fs::create_dir_all(escaping.join("host")),
        "create escaping host",
    );
    expect_ok(
        fs::write(
            escaping.join("app.toml"),
            app_manifest("freya.test.escaping", "Escaping"),
        ),
        "write escaping manifest",
    );
    expect_ok(
        symlink(&outside_entry, escaping.join("host").join("init.lua")),
        "symlink escaping entry",
    );
    let error = expect_package_err(
        discover_packages(&[escape_root]),
        RuntimeErrorCode::ManifestPathEscape,
    );
    assert!(error.message().contains("outside package root"), "{error}");
}

#[test]
fn discovery_rejects_stray_files_and_malformed_package_layouts() {
    let directory = TestDirectory::new("layout");
    let stray_root = directory.path().join("stray-root");
    expect_ok(fs::create_dir_all(&stray_root), "create stray root");
    expect_ok(
        fs::write(stray_root.join("notes.txt"), "stray"),
        "write stray file",
    );
    let error = expect_package_err(
        discover_packages(&[stray_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(error.message().contains("stray file"), "{error}");

    let empty_readme_root = directory.path().join("empty-readme-root");
    expect_ok(fs::create_dir_all(&empty_readme_root), "create readme root");
    expect_ok(
        fs::write(empty_readme_root.join("README.md"), "   \n"),
        "write empty README",
    );
    let error = expect_package_err(
        discover_packages(&[empty_readme_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(error.message().contains("must not be empty"), "{error}");

    let missing_manifest_root = directory.path().join("missing-manifest-root");
    expect_ok(
        fs::create_dir_all(missing_manifest_root.join("broken").join("host")),
        "create package without manifest",
    );
    expect_ok(
        fs::write(
            missing_manifest_root
                .join("broken")
                .join("host")
                .join("init.lua"),
            "return {}\n",
        ),
        "write entry without manifest",
    );
    let error = expect_package_err(
        discover_packages(&[missing_manifest_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(error.message().contains("app.toml"), "{error}");

    let directory_manifest_root = directory.path().join("directory-manifest-root");
    expect_ok(
        fs::create_dir_all(directory_manifest_root.join("broken").join("app.toml")),
        "create app.toml directory",
    );
    let error = expect_package_err(
        discover_packages(&[directory_manifest_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(error.message().contains("regular file"), "{error}");

    let non_lua_root = directory.path().join("non-lua-root");
    let package_root = non_lua_root.join("app");
    expect_ok(
        fs::create_dir_all(package_root.join("host")),
        "create non-lua package",
    );
    expect_ok(
        fs::write(
            package_root.join("app.toml"),
            app_manifest("freya.test.non-lua", "Non Lua").replace("host/init.lua", "host/init.txt"),
        ),
        "write non-lua manifest",
    );
    expect_ok(
        fs::write(package_root.join("host").join("init.txt"), "return {}\n"),
        "write non-lua entry",
    );
    let error = expect_package_err(
        discover_packages(&[non_lua_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(error.message().contains(".lua"), "{error}");

    let invalid_lua_root = directory.path().join("invalid-lua-root");
    let _ = write_package(
        &invalid_lua_root,
        "app",
        &app_manifest("freya.test.invalid-lua", "Invalid Lua"),
        "local function broken(\n",
    );
    let error = expect_package_err(
        discover_packages(&[invalid_lua_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(error.message().contains("invalid"), "{error}");

    let escape_root = directory.path().join("escape-entry-root");
    let _ = write_package(
        &escape_root,
        "app",
        &app_manifest("freya.test.escape-entry", "Escape Entry")
            .replace("host/init.lua", "host/../../outside.lua"),
        "return {}\n",
    );
    let error = expect_package_err(
        discover_packages(&[escape_root]),
        RuntimeErrorCode::ManifestPathEscape,
    );
    assert!(error.message().contains(".."), "{error}");
}

#[test]
fn discovery_rejects_malformed_unsupported_unreadable_and_duplicate_packages() {
    let directory = TestDirectory::new("manifests");

    let malformed_root = directory.path().join("malformed-root");
    let _ = write_package(
        &malformed_root,
        "app",
        "schema = \"manifest/v1\"\nunknown_field = true\n",
        "return {}\n",
    );
    let error = expect_package_err(
        discover_packages(&[malformed_root]),
        RuntimeErrorCode::ManifestInvalid,
    );
    assert!(!error.message().is_empty());

    let unsupported_root = directory.path().join("unsupported-root");
    let _ = write_package(
        &unsupported_root,
        "app",
        &app_manifest("freya.test.unsupported", "Unsupported")
            .replace("manifest/v1", "manifest/v2"),
        "return {}\n",
    );
    expect_package_err(
        discover_packages(&[unsupported_root]),
        RuntimeErrorCode::ManifestUnsupported,
    );

    let non_utf8_root = directory.path().join("non-utf8-root");
    let package_root = write_package(
        &non_utf8_root,
        "app",
        &app_manifest("freya.test.non-utf8", "Non UTF-8"),
        "return {}\n",
    );
    expect_ok(
        fs::write(package_root.join("app.toml"), [0xff, 0xfe, 0xfd]),
        "write non-utf8 manifest",
    );
    expect_package_err(
        discover_packages(&[non_utf8_root]),
        RuntimeErrorCode::ManifestInvalid,
    );

    let first_root = directory.path().join("first-root");
    let second_root = directory.path().join("second-root");
    let _ = write_package(
        &first_root,
        "first",
        &app_manifest("freya.test.duplicate", "First"),
        "return {}\n",
    );
    let second_package = write_package(
        &second_root,
        "second",
        &app_manifest("freya.test.duplicate", "Second"),
        "return {}\n",
    );
    let error = expect_package_err(
        discover_packages(&[first_root, second_root]),
        RuntimeErrorCode::PackageDuplicate,
    );
    assert!(error.message().contains("freya.test.duplicate"), "{error}");
    let second_canonical = match fs::canonicalize(&second_package) {
        Ok(path) => path,
        Err(_) => second_package.clone(),
    };
    assert!(
        error
            .message()
            .contains(&second_canonical.display().to_string()),
        "duplicate diagnostic should name both roots: {error}"
    );
}

#[test]
fn binding_preserves_manifest_data_and_capabilities_stay_requests_without_early_execution() {
    let directory = TestDirectory::new("binding");
    let root = directory.path().join("packages");
    let package_root = write_package(
        &root,
        "alpha",
        &app_manifest("freya.test.alpha-app", "Alpha Test App"),
        r#"freya.app.command("alpha.ready", function() return { ready = true } end)"#,
    );
    let manifest_path = package_root.join("app.toml");
    let manifest = expect_ok(
        PackageManifest::parse_file(&manifest_path),
        "parse fixture manifest",
    );
    let bound = expect_ok(
        LuaPackage::from_manifest(manifest.clone(), &package_root),
        "bind manifest",
    );
    let canonical_root = expect_ok(fs::canonicalize(&package_root), "canonical package root");
    assert_eq!(bound.kind(), Some(PackageKind::App));
    assert_eq!(bound.manifest(), Some(&manifest));
    assert_eq!(bound.trust_mode(), RealmTrustMode::AppManaged);
    assert_eq!(
        bound.manifest().map(|item| item.config().settings().len()),
        Some(1)
    );
    assert!(bound.manifest().is_some_and(|item| item.ui().is_some()));
    assert_eq!(
        bound.manifest().and_then(|item| item.metadata().title()),
        Some("Alpha Test App")
    );
    assert_eq!(
        bound
            .manifest()
            .map(|item| item.capabilities().requests().len()),
        Some(2)
    );
    match bound.source() {
        PackageSource::File { path, module_root } => {
            assert_eq!(
                path.as_path(),
                expect_ok(
                    fs::canonicalize(package_root.join("host").join("init.lua")),
                    "canonical entry"
                )
                .as_path()
            );
            assert_eq!(module_root.as_deref(), Some(canonical_root.as_path()));
        }
        other => panic!("manifest binding must produce a file source, got {other:?}"),
    }

    let discovered = expect_ok(discover_packages(&[root]), "discover fixture package");
    let package = match discovered.get(&expect_ok(PackageId::new("freya.test.alpha-app"), "id")) {
        Some(package) => package,
        None => panic!("discovered package missing"),
    };
    let provider = LuaPackage::new("freya.test.service-provider", "1.0.0")
        .provide("test.service")
        .with_source(PackageSource::inline(
            r#"freya.context.register_service("test.service", function() return { ready = true } end)"#,
            "@freya.test.service-provider/init.lua",
        ));
    let runtime = Runtime::without_provider();
    let instance = expect_ok(
        block_on(runtime.start_app(package.lua_package().clone(), vec![provider])),
        "start manifest-bound app",
    );
    let grants = expect_ok(
        runtime.effective_plugin_capabilities(&instance, "freya.test.alpha-app"),
        "read effective grants",
    );
    assert!(
        grants.is_empty(),
        "manifest capability declarations must never grant authority"
    );
    let _report = expect_ok(block_on(runtime.stop_app(&instance)), "stop app");

    let source_request = CapabilityRequest::Storage(StorageScope::App);
    let declaration = CapabilityDeclaration::new([source_request, CapabilityRequest::Model]);
    let from_manifest = manifest.capabilities();
    assert_eq!(from_manifest, &declaration);
}

#[test]
fn plugin_descriptor_preserves_optional_service_requirements() {
    let host = LuaHost::new(support::test_dispatcher());
    let package = LuaPackage::new("lua.descriptor.optional", "1.0.0")
        .provide("svc.provided")
        .require("svc.required")
        .optional_require("svc.optional");
    let factory = LuaPluginFactory::new(Arc::new(host), package);
    let descriptor = PluginFactory::descriptor(&factory);
    let provides: Vec<&str> = descriptor
        .provides()
        .iter()
        .map(|item| item.name())
        .collect();
    let requires: Vec<&str> = descriptor
        .requires()
        .iter()
        .map(|item| item.name())
        .collect();
    let optional: Vec<&str> = descriptor
        .optional_requires()
        .iter()
        .map(|item| item.name())
        .collect();
    assert_eq!(provides, vec!["svc.provided"]);
    assert_eq!(requires, vec!["svc.required"]);
    assert_eq!(optional, vec!["svc.optional"]);
}

#[test]
fn discovered_app_launches_with_package_root_module_confinement_after_discovery() {
    let directory = TestDirectory::new("module-root");
    let root = directory.path().join("packages");
    let package_root = write_package(
        &root,
        "modular",
        r#"schema = "manifest/v1"
id = "freya.test.modular"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
"#,
        r#"
local value = require("lib.value")
freya.app.command("probe", function()
    return { value = value.value }
end)
"#,
    );
    expect_ok(
        fs::create_dir_all(package_root.join("lib")),
        "create package module dir",
    );
    expect_ok(
        fs::write(
            package_root.join("lib").join("value.lua"),
            r#"return { value = "from-package-root" }"#,
        ),
        "write package module",
    );
    let discovered = expect_ok(discover_packages(&[root]), "discover modular package");
    let bundle = expect_ok(
        discovered.assemble_bundle(&expect_ok(PackageId::new("freya.test.modular"), "id")),
        "assemble modular bundle",
    );
    let runtime = Runtime::without_provider();
    let (app, plugins) = bundle.launch_packages();
    let instance = expect_ok(
        block_on(runtime.start_app(app, plugins)),
        "start modular app",
    );
    let outcome = expect_ok(
        block_on(runtime.run(&instance, "probe", freya_runtime::HostValue::Null)),
        "run modular probe",
    );
    assert_eq!(
        outcome.value().get("value"),
        Some(&freya_runtime::HostValue::String(
            "from-package-root".to_owned()
        ))
    );
    let _report = expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn plugin_and_skill_packages_are_rejected_as_apps_and_skills_as_private_plugins() {
    let directory = TestDirectory::new("kinds");
    let root = directory.path().join("packages");
    let _ = write_package(
        &root,
        "app",
        &app_manifest("freya.test.kind-app", "Kind App")
            .replace("inject = [\"test.service\"]\n", "")
            .replace("optional_inject = [\"test.telemetry\"]\n", ""),
        r#"freya.app.command("ready", function() return { ready = true } end)"#,
    );
    let _ = write_package(
        &root,
        "plugin",
        &plugin_manifest("freya.test.kind-plugin", "Kind Plugin"),
        "local value = 1\nreturn value\n",
    );
    let _ = write_package(
        &root,
        "skill",
        &skill_manifest("freya.test.kind-skill", "Kind Skill"),
        "local value = 1\nreturn value\n",
    );
    let discovered = expect_ok(discover_packages(&[root]), "discover kind packages");
    let plugin = match discovered.get(&expect_ok(
        PackageId::new("freya.test.kind-plugin"),
        "plugin id",
    )) {
        Some(package) => package,
        None => panic!("plugin missing"),
    };
    let skill = match discovered.get(&expect_ok(
        PackageId::new("freya.test.kind-skill"),
        "skill id",
    )) {
        Some(package) => package,
        None => panic!("skill missing"),
    };
    let app = match discovered.get(&expect_ok(PackageId::new("freya.test.kind-app"), "app id")) {
        Some(package) => package,
        None => panic!("app missing"),
    };
    let runtime = Runtime::without_provider();
    let error = expect_package_err(
        block_on(runtime.start_app(plugin.lua_package().clone(), Vec::new())),
        RuntimeErrorCode::PackageNotLaunchable,
    );
    assert!(error.message().contains("plugin"), "{error}");
    let error = expect_package_err(
        block_on(runtime.start_app(skill.lua_package().clone(), Vec::new())),
        RuntimeErrorCode::PackageNotLaunchable,
    );
    assert!(error.message().contains("skill"), "{error}");
    let error = expect_package_err(
        block_on(runtime.start_app(app.lua_package().clone(), vec![skill.lua_package().clone()])),
        RuntimeErrorCode::PackageNotLaunchable,
    );
    assert!(error.message().contains("skill"), "{error}");
    let error = expect_package_err(
        block_on(runtime.start_app(app.lua_package().clone(), vec![app.lua_package().clone()])),
        RuntimeErrorCode::PackageNotLaunchable,
    );
    assert!(error.message().contains("app-private plugin"), "{error}");

    let instance = expect_ok(
        block_on(runtime.start_app(
            app.lua_package().clone(),
            vec![plugin.lua_package().clone()],
        )),
        "start app with private plugin",
    );
    let _report = expect_ok(block_on(runtime.stop_app(&instance)), "stop app");
}

#[test]
fn discovery_rejects_oversized_root_readmes_and_lua_sources_before_loading_them() {
    let directory = TestDirectory::new("oversized");
    let oversized_bytes = match usize::try_from(PackageInstallLimits::DEFAULT_MAX_FILE_BYTES) {
        Ok(limit) => limit + 1,
        Err(_) => panic!("the package file byte limit must fit usize on this target"),
    };

    let readme_root = directory.path().join("readme-root");
    expect_ok(fs::create_dir_all(&readme_root), "create readme root");
    expect_ok(
        fs::write(readme_root.join("README.md"), "a".repeat(oversized_bytes)),
        "write oversized root README",
    );
    let error = expect_package_err(
        discover_packages(&[readme_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(
        error.message().contains("byte file limit"),
        "oversized README must be rejected by the bounded read: {error}"
    );

    let source_root = directory.path().join("source-root");
    let _package = write_package(
        &source_root,
        "app",
        &app_manifest("freya.test.oversized-source", "Oversized Source"),
        &format!("-- {}\nreturn {{}}\n", "a".repeat(oversized_bytes)),
    );
    let error = expect_package_err(
        discover_packages(&[source_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(
        error.message().contains("byte file limit"),
        "oversized Lua source must be rejected by the bounded read: {error}"
    );
}

#[test]
fn discovery_rejects_hidden_entries_inside_package_trees() {
    let directory = TestDirectory::new("hidden-entries");
    let hidden_file_root = directory.path().join("hidden-file-root");
    let hidden_file_package = write_package(
        &hidden_file_root,
        "app",
        &app_manifest("freya.test.hidden-file", "Hidden File"),
        "return {}\n",
    );
    expect_ok(
        fs::write(hidden_file_package.join(".secret"), "hidden"),
        "write hidden file",
    );
    let error = expect_package_err(
        discover_packages(&[hidden_file_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(
        error.message().contains("hidden"),
        "a hidden package file must be rejected by discovery: {error}"
    );

    let hidden_directory_root = directory.path().join("hidden-directory-root");
    let hidden_directory_package = write_package(
        &hidden_directory_root,
        "app",
        &app_manifest("freya.test.hidden-directory", "Hidden Directory"),
        "return {}\n",
    );
    expect_ok(
        fs::create_dir_all(hidden_directory_package.join("host").join(".hidden")),
        "create hidden directory",
    );
    expect_ok(
        fs::write(
            hidden_directory_package
                .join("host")
                .join(".hidden")
                .join("module.lua"),
            "return {}\n",
        ),
        "write hidden directory module",
    );
    let error = expect_package_err(
        discover_packages(&[hidden_directory_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(
        error.message().contains("hidden"),
        "a hidden package directory must be rejected by discovery: {error}"
    );
}

#[test]
fn discovery_rejects_package_trees_beyond_the_shared_install_limits() {
    let directory = TestDirectory::new("tree-limits");

    let file_count_root = directory.path().join("file-count-root");
    let file_count_package = write_package(
        &file_count_root,
        "app",
        &app_manifest("freya.test.too-many-files", "Too Many Files"),
        "return {}\n",
    );
    for index in 0..(PackageInstallLimits::DEFAULT_MAX_FILES - 1) {
        expect_ok(
            fs::write(
                file_count_package
                    .join("host")
                    .join(format!("mod{index:03}.lua")),
                "return\n",
            ),
            "write package module",
        );
    }
    let error = expect_package_err(
        discover_packages(&[file_count_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(
        error.message().contains(&format!(
            "maximum of {} files",
            PackageInstallLimits::DEFAULT_MAX_FILES
        )),
        "an oversized package file count must be rejected: {error}"
    );

    let directory_count_root = directory.path().join("directory-count-root");
    let directory_count_package = write_package(
        &directory_count_root,
        "app",
        &app_manifest("freya.test.too-many-directories", "Too Many Directories"),
        "return {}\n",
    );
    for index in 0..PackageInstallLimits::DEFAULT_MAX_DIRECTORIES {
        expect_ok(
            fs::create_dir_all(
                directory_count_package
                    .join("host")
                    .join(format!("dir{index:02}")),
            ),
            "create package directory",
        );
    }
    let error = expect_package_err(
        discover_packages(&[directory_count_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(
        error.message().contains(&format!(
            "maximum of {} directories",
            PackageInstallLimits::DEFAULT_MAX_DIRECTORIES
        )),
        "an oversized package directory count must be rejected: {error}"
    );

    let depth_root = directory.path().join("depth-root");
    let depth_package = write_package(
        &depth_root,
        "app",
        &app_manifest("freya.test.too-deep", "Too Deep"),
        "return {}\n",
    );
    let mut nested = depth_package.join("host");
    for index in 0..PackageInstallLimits::DEFAULT_MAX_DEPTH {
        nested = nested.join(format!("d{index:02}"));
        expect_ok(fs::create_dir_all(&nested), "create nested directory");
    }
    let error = expect_package_err(
        discover_packages(&[depth_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(
        error.message().contains(&format!(
            "maximum depth of {}",
            PackageInstallLimits::DEFAULT_MAX_DEPTH
        )),
        "an oversized package depth must be rejected: {error}"
    );

    let path_root = directory.path().join("path-root");
    let path_package = write_package(
        &path_root,
        "app",
        &app_manifest("freya.test.path-too-long", "Path Too Long"),
        "return {}\n",
    );
    let long_first = "a".repeat(255);
    let long_second = "b".repeat(255);
    expect_ok(
        fs::create_dir_all(path_package.join(&long_first).join(&long_second)),
        "create long path directories",
    );
    expect_ok(
        fs::write(
            path_package
                .join(&long_first)
                .join(&long_second)
                .join("c.lua"),
            "return {}\n",
        ),
        "write long path module",
    );
    let error = expect_package_err(
        discover_packages(&[path_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(
        error.message().contains(&format!(
            "{} byte path limit",
            PackageInstallLimits::DEFAULT_MAX_PATH_BYTES
        )),
        "an oversized package path must be rejected: {error}"
    );

    let total_bytes_root = directory.path().join("total-bytes-root");
    let total_bytes_package = write_package(
        &total_bytes_root,
        "app",
        &app_manifest("freya.test.too-many-bytes", "Too Many Bytes"),
        "return {}\n",
    );
    let file_limit = match usize::try_from(PackageInstallLimits::DEFAULT_MAX_FILE_BYTES) {
        Ok(limit) => limit,
        Err(_) => panic!("the package file byte limit must fit usize on this target"),
    };
    let large_source = format!(
        "-- {}\nreturn\n",
        "a".repeat(file_limit - "-- \nreturn\n".len())
    );
    assert_eq!(large_source.len(), file_limit);
    for name in ["large-a.lua", "large-b.lua", "large-c.lua", "large-d.lua"] {
        expect_ok(
            fs::write(total_bytes_package.join("host").join(name), &large_source),
            "write large Lua source",
        );
    }
    let error = expect_package_err(
        discover_packages(&[total_bytes_root]),
        RuntimeErrorCode::PackageLayoutInvalid,
    );
    assert!(
        error.message().contains(&format!(
            "{} byte total limit",
            PackageInstallLimits::DEFAULT_MAX_TOTAL_BYTES
        )),
        "an oversized package byte total must be rejected: {error}"
    );
}

#[test]
fn discovery_accepts_package_trees_at_the_default_structural_bounds() {
    let directory = TestDirectory::new("tree-boundary");
    let root = directory.path().join("boundary-root");
    let package_root = write_package(
        &root,
        "boundary",
        &app_manifest("freya.test.boundary", "Boundary"),
        "return {}\n",
    );

    // `host` is depth 1. A chain of fifteen directories reaches depth 16.
    let mut nested = package_root.join("host");
    for index in 1..PackageInstallLimits::DEFAULT_MAX_DEPTH {
        nested = nested.join(format!("d{index:02}"));
        expect_ok(
            fs::create_dir_all(&nested),
            "create boundary depth directory",
        );
    }
    // `host`, the fifteen chain directories and forty-eight siblings make 64.
    let extra_directories =
        PackageInstallLimits::DEFAULT_MAX_DIRECTORIES - PackageInstallLimits::DEFAULT_MAX_DEPTH;
    for index in 0..extra_directories {
        expect_ok(
            fs::create_dir_all(package_root.join("host").join(format!("extra{index:02}"))),
            "create boundary sibling directory",
        );
    }
    // `app.toml` and `host/init.lua` plus 254 modules make 256 files.
    let extra_files = PackageInstallLimits::DEFAULT_MAX_FILES - 2;
    for index in 0..extra_files {
        expect_ok(
            fs::write(
                package_root.join("host").join(format!("mod{index:03}.lua")),
                "return\n",
            ),
            "write boundary module",
        );
    }

    let discovered = expect_ok(discover_packages(&[root]), "discover boundary package");
    assert_eq!(discovered.packages().len(), 1);
    assert_eq!(
        discovered.packages()[0].id().as_str(),
        "freya.test.boundary"
    );
}
