//! Host-owned local package installation and uninstallation store tests.
//!
//! These integration tests drive `freya_runtime::package::PackageStore` with
//! temporary package roots and sources. They assert bounded validation without
//! package code execution, staged atomic installation, discovery/bundle/launch
//! visibility after install and uninstall, replace-policy version ordering with
//! preserved previous installations on failure, exact-directory uninstallation
//! and per-root mutation consistency.

use std::fmt;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use freya_runtime::{
    discover_packages, HostValue, PackageId, PackageInstallLimits, PackageKind,
    PackageReplacePolicy, PackageStore, Runtime, RuntimeError, RuntimeErrorCode,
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
    match result {
        Ok(_) => panic!("expected a structured runtime error"),
        Err(error) => error,
    }
}

fn expect_install_err<T>(result: Result<T, RuntimeError>, code: RuntimeErrorCode) -> RuntimeError {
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
            "freya-runtime-package-install-{label}-{}-{counter}",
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

fn manifest_for(kind: &str, id: &str, version: &str) -> String {
    let extra = if kind == "plugin" && id == "freya.install.sample-plugin" {
        "provide = [\"install.service\"]\n"
    } else if id == "freya.install.sample-app" {
        "inject = [\"install.service\"]\n"
    } else {
        ""
    };
    format!(
        "schema = \"manifest/v1\"\nid = \"{id}\"\nkind = \"{kind}\"\nversion = \"{version}\"\napi_version = 1\nengine = \"lua5.4\"\nentry = \"host/init.lua\"\n{extra}"
    )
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

fn write_source_package(
    base: &Path,
    directory: &str,
    kind: &str,
    id: &str,
    version: &str,
    entry: &str,
) -> PathBuf {
    write_package(base, directory, &manifest_for(kind, id, version), entry)
}

fn assert_no_hidden_entries(root: &Path) {
    let mut names = Vec::new();
    for entry in expect_ok(fs::read_dir(root), "read package root") {
        let entry = expect_ok(entry, "read package root entry");
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(_) => panic!("package root entry must be UTF-8"),
        };
        names.push(name);
    }
    names.sort();
    assert!(
        names.iter().all(|name| !name.starts_with('.')),
        "package root must not retain hidden staging or backup entries: {names:?}"
    );
}

fn package_id(value: &str) -> PackageId {
    expect_ok(PackageId::new(value), "valid package id")
}

#[test]
fn installing_a_local_package_commits_atomically_and_is_discoverable_bundleable_and_loadable() {
    let directory = TestDirectory::new("vertical");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let sources = directory.path().join("sources");

    let app_source = write_source_package(
        &sources,
        "sample-app",
        "app",
        "freya.install.sample-app",
        "1.0.0",
        r#"
local value = require("host.lib.value")
freya.app.command("probe", function()
    return { value = value.value }
end)
"#,
    );
    expect_ok(
        fs::create_dir_all(app_source.join("host").join("lib")),
        "create source module dir",
    );
    expect_ok(
        fs::write(
            app_source.join("host").join("lib").join("value.lua"),
            "return { value = \"installed\" }\n",
        ),
        "write source module",
    );
    let plugin_source = write_source_package(
        &sources,
        "sample-plugin",
        "plugin",
        "freya.install.sample-plugin",
        "0.2.0",
        "freya.context.register_service(\"install.service\", function() return { service = true } end)\n",
    );

    let store = expect_ok(PackageStore::open(&root), "open package store");
    assert_eq!(
        store.root(),
        expect_ok(fs::canonicalize(&root), "canonical root")
    );
    assert_eq!(store.limits(), PackageInstallLimits::default());
    let app = expect_ok(store.install_directory(&app_source), "install app package");
    assert_eq!(app.id().as_str(), "freya.install.sample-app");
    assert_eq!(app.version().as_str(), "1.0.0");
    assert_eq!(app.kind(), PackageKind::App);
    assert_eq!(
        app.package_root(),
        store.root().join("freya.install.sample-app")
    );
    let plugin = expect_ok(
        store.install_directory(&plugin_source),
        "install plugin package",
    );
    assert_eq!(plugin.id().as_str(), "freya.install.sample-plugin");
    assert_eq!(plugin.kind(), PackageKind::Plugin);
    assert_no_hidden_entries(&root);

    let listed = expect_ok(store.list(), "list installed packages");
    let listed_ids: Vec<&str> = listed.iter().map(|package| package.id().as_str()).collect();
    assert_eq!(
        listed_ids,
        ["freya.install.sample-app", "freya.install.sample-plugin"]
    );
    let looked_up = expect_ok(
        store.lookup(&package_id("freya.install.sample-app")),
        "lookup installed app",
    );
    assert_eq!(
        looked_up.map(|package| package.version().as_str().to_owned()),
        Some("1.0.0".to_owned())
    );
    assert_eq!(
        expect_ok(
            store.lookup(&package_id("freya.install.missing")),
            "lookup absent"
        ),
        None
    );

    let discovered = expect_ok(
        discover_packages(std::slice::from_ref(&root)),
        "discovery reflects installed packages",
    );
    assert_eq!(discovered.packages().len(), 2);
    let bundle = expect_ok(
        discovered.assemble_bundle(&package_id("freya.install.sample-app")),
        "assemble installed app bundle",
    );
    assert_eq!(bundle.plugins().len(), 1);
    assert_eq!(
        bundle.plugins()[0].id().as_str(),
        "freya.install.sample-plugin"
    );
    let runtime = Runtime::without_provider();
    let (app_package, plugin_packages) = bundle.launch_packages();
    let instance = expect_ok(
        block_on(runtime.start_app(app_package, plugin_packages)),
        "start installed app bundle",
    );
    let outcome = expect_ok(
        block_on(runtime.run(&instance, "probe", HostValue::Null)),
        "run installed app command",
    );
    assert_eq!(
        outcome.value().get("value"),
        Some(&HostValue::String("installed".to_owned()))
    );
    let _report = expect_ok(block_on(runtime.stop_app(&instance)), "stop app");

    let _removed = expect_ok(
        store.uninstall(&package_id("freya.install.sample-app")),
        "uninstall app package",
    );
    let discovered = expect_ok(
        discover_packages(std::slice::from_ref(&root)),
        "discovery reflects uninstall",
    );
    let remaining: Vec<&str> = discovered
        .packages()
        .iter()
        .map(|package| package.id().as_str())
        .collect();
    assert_eq!(remaining, ["freya.install.sample-plugin"]);
    assert_no_hidden_entries(&root);
}

#[test]
fn duplicate_ids_and_version_ordering_follow_the_explicit_replace_policy() {
    let directory = TestDirectory::new("replace");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let sources = directory.path().join("sources");
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let id = "freya.install.replace";
    let versioned = |directory_name: &str, version: &str| {
        write_source_package(
            &sources,
            directory_name,
            "app",
            id,
            version,
            &format!(
                "freya.app.command(\"version\", function() return {{ version = \"{version}\" }} end)\n"
            ),
        )
    };

    let first = versioned("v1", "1.0.0");
    let _installed = expect_ok(store.install_directory(&first), "install first version");
    let duplicate = expect_install_err(
        store.install_directory(&first),
        RuntimeErrorCode::PackageInstallConflict,
    );
    assert!(duplicate.message().contains(id), "{duplicate}");

    let same = versioned("same", "1.0.0");
    let _conflict = expect_install_err(
        store.install_directory_with_policy(&same, PackageReplacePolicy::AllowNewerVersion),
        RuntimeErrorCode::PackageInstallConflict,
    );
    let older = versioned("older", "0.9.0");
    let _conflict = expect_install_err(
        store.install_directory_with_policy(&older, PackageReplacePolicy::AllowNewerVersion),
        RuntimeErrorCode::PackageInstallConflict,
    );

    let newer = versioned("newer", "1.2.0");
    let upgraded = expect_ok(
        store.install_directory_with_policy(&newer, PackageReplacePolicy::AllowNewerVersion),
        "replace with newer version",
    );
    assert_eq!(upgraded.version().as_str(), "1.2.0");
    assert_eq!(
        upgraded.package_root(),
        store.root().join("freya.install.replace")
    );
    let installed_entry = expect_ok(
        fs::read_to_string(upgraded.package_root().join("host").join("init.lua")),
        "read replaced entry",
    );
    assert!(installed_entry.contains("1.2.0"), "{installed_entry}");
    assert_eq!(
        expect_ok(store.list(), "list after replace").len(),
        1,
        "replace must not leave the previous package behind"
    );
    assert_no_hidden_entries(&root);

    let pre_alpha = versioned("pre-alpha", "2.0.0-alpha.1");
    let _installed = expect_ok(
        store.install_directory_with_policy(&pre_alpha, PackageReplacePolicy::AllowNewerVersion),
        "install newer pre-release",
    );
    let pre_beta = versioned("pre-beta", "2.0.0-alpha.2");
    let _installed = expect_ok(
        store.install_directory_with_policy(&pre_beta, PackageReplacePolicy::AllowNewerVersion),
        "replace with lexically newer pre-release identifier",
    );
    let release = versioned("release", "2.0.0");
    let _installed = expect_ok(
        store.install_directory_with_policy(&release, PackageReplacePolicy::AllowNewerVersion),
        "release supersedes pre-release",
    );
    let build_only = versioned("build", "2.0.0+build.5");
    let _conflict = expect_install_err(
        store.install_directory_with_policy(&build_only, PackageReplacePolicy::AllowNewerVersion),
        RuntimeErrorCode::PackageInstallConflict,
    );
    let looked_up = expect_ok(store.lookup(&package_id(id)), "lookup replaced package");
    assert_eq!(
        looked_up.map(|package| package.version().as_str().to_owned()),
        Some("2.0.0".to_owned())
    );
    assert_no_hidden_entries(&root);
}

#[test]
fn invalid_sources_are_rejected_before_commit_and_preserve_the_previous_installation() {
    let directory = TestDirectory::new("invalid");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let sources = directory.path().join("sources");
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let baseline_source = write_source_package(
        &sources,
        "baseline",
        "app",
        "freya.install.baseline",
        "1.0.0",
        "return {}\n",
    );
    let baseline = expect_ok(
        store.install_directory(&baseline_source),
        "install baseline",
    );
    let baseline_root = baseline.package_root().to_path_buf();

    let assert_baseline_intact = || {
        let looked_up = expect_ok(
            store.lookup(&package_id("freya.install.baseline")),
            "lookup baseline",
        );
        let looked_up = match looked_up {
            Some(package) => package,
            None => panic!("baseline must remain installed"),
        };
        assert_eq!(looked_up.version().as_str(), "1.0.0");
        assert_eq!(looked_up.package_root(), baseline_root);
        assert_no_hidden_entries(&root);
    };

    let broken_lua = write_source_package(
        &sources,
        "broken-lua",
        "app",
        "freya.install.baseline",
        "2.0.0",
        "local function broken(\n",
    );
    let error = expect_install_err(
        store.install_directory_with_policy(&broken_lua, PackageReplacePolicy::AllowNewerVersion),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert!(error.message().contains("Lua"), "{error}");
    assert_baseline_intact();

    let malformed_manifest = sources.join("malformed-manifest");
    write_package(
        &malformed_manifest,
        "package",
        "schema = \"manifest/v1\"\nid = \"Upper\"\n",
        "return {}\n",
    );
    let _error = expect_install_err(
        store.install_directory(&malformed_manifest.join("package")),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert_baseline_intact();

    let missing_manifest = sources.join("missing-manifest");
    expect_ok(
        fs::create_dir_all(missing_manifest.join("host")),
        "create missing manifest package",
    );
    expect_ok(
        fs::write(
            missing_manifest.join("host").join("init.lua"),
            "return {}\n",
        ),
        "write missing manifest entry",
    );
    let _error = expect_install_err(
        store.install_directory(&missing_manifest),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert_baseline_intact();

    let escaping_entry = write_package(
        &sources,
        "escaping-entry",
        &manifest_for("app", "freya.install.baseline", "2.0.0")
            .replace("\"host/init.lua\"", "\"../escape.lua\""),
        "return {}\n",
    );
    let error = expect_install_err(
        store.install_directory_with_policy(
            &escaping_entry,
            PackageReplacePolicy::AllowNewerVersion,
        ),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert!(error.message().contains("entry"), "{error}");
    assert_baseline_intact();

    let native = write_source_package(
        &sources,
        "native",
        "app",
        "freya.install.native",
        "1.0.0",
        "return {}\n",
    );
    expect_ok(
        fs::write(native.join("host").join("native.so"), "not a real library"),
        "write native artifact",
    );
    let error = expect_install_err(
        store.install_directory(&native),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert!(
        error.message().contains("native") || error.message().contains(".lua"),
        "{error}"
    );
    assert_baseline_intact();

    let bytecode_file = write_source_package(
        &sources,
        "bytecode-file",
        "app",
        "freya.install.bytecode",
        "1.0.0",
        "return {}\n",
    );
    expect_ok(
        fs::write(bytecode_file.join("host").join("module.luac"), "bytecode"),
        "write luac artifact",
    );
    let _error = expect_install_err(
        store.install_directory(&bytecode_file),
        RuntimeErrorCode::PackageInstallInvalid,
    );

    let bytecode_entry = write_source_package(
        &sources,
        "bytecode-entry",
        "app",
        "freya.install.baseline",
        "2.0.0",
        "\u{1b}LuaS\u{0}\n",
    );
    let _error = expect_install_err(
        store.install_directory_with_policy(
            &bytecode_entry,
            PackageReplacePolicy::AllowNewerVersion,
        ),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert_baseline_intact();

    let hidden = write_source_package(
        &sources,
        "hidden",
        "app",
        "freya.install.hidden",
        "1.0.0",
        "return {}\n",
    );
    expect_ok(
        fs::write(hidden.join(".secret"), "hidden"),
        "write hidden entry",
    );
    let error = expect_install_err(
        store.install_directory(&hidden),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert!(error.message().contains("hidden"), "{error}");
    assert_baseline_intact();

    let non_utf8 = write_source_package(
        &sources,
        "non-utf8",
        "app",
        "freya.install.nonutf8",
        "1.0.0",
        "return {}\n",
    );
    expect_ok(
        fs::write(non_utf8.join("host").join("notes.txt"), "not Lua"),
        "write non-Lua entry",
    );
    let _error = expect_install_err(
        store.install_directory(&non_utf8),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert_baseline_intact();
}

#[test]
fn install_limits_bound_files_directories_bytes_paths_and_depth() {
    let directory = TestDirectory::new("limits");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let sources = directory.path().join("sources");
    let source = write_source_package(
        &sources,
        "modular",
        "app",
        "freya.install.limits",
        "1.0.0",
        "local value = require(\"host.lib.value\")\nreturn { value = value }\n",
    );
    expect_ok(
        fs::create_dir_all(source.join("host").join("lib")),
        "create nested module dir",
    );
    expect_ok(
        fs::write(
            source.join("host").join("lib").join("value.lua"),
            "return \"bounded\"\n",
        ),
        "write nested module",
    );

    let cases = [
        PackageInstallLimits::default().with_max_files(1),
        PackageInstallLimits::default().with_max_directories(1),
        PackageInstallLimits::default().with_max_file_bytes(16),
        PackageInstallLimits::default().with_max_total_bytes(32),
        PackageInstallLimits::default().with_max_depth(1),
        PackageInstallLimits::default().with_max_path_bytes(4),
    ];
    for (index, limits) in cases.into_iter().enumerate() {
        let scoped_root = directory.path().join(format!("plugins-{index}"));
        expect_ok(fs::create_dir_all(&scoped_root), "create scoped root");
        let store = expect_ok(
            PackageStore::open_with_limits(&scoped_root, limits),
            "open scoped store",
        );
        let error = expect_install_err(
            store.install_directory(&source),
            RuntimeErrorCode::PackageInstallInvalid,
        );
        assert!(!error.message().is_empty());
        assert_no_hidden_entries(&scoped_root);
        assert!(
            expect_ok(store.list(), "list scoped store").is_empty(),
            "rejected install {index} must not commit a package"
        );
    }

    let store = expect_ok(
        PackageStore::open_with_limits(&root, PackageInstallLimits::default()),
        "open store with default limits",
    );
    let installed = expect_ok(
        store.install_directory(&source),
        "default limits accept bounded package",
    );
    assert_eq!(installed.id().as_str(), "freya.install.limits");
    assert_no_hidden_entries(&root);
}

#[test]
fn install_limits_accept_a_package_at_exact_boundaries_and_reject_hidden_directories() {
    let directory = TestDirectory::new("limit-boundary");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let sources = directory.path().join("sources");
    let manifest = manifest_for("app", "freya.install.boundary", "1.0.0");
    let entry = "return {}\n";
    let module = "return { value = 1 }\n";
    let source = write_source_package(
        &sources,
        "boundary",
        "app",
        "freya.install.boundary",
        "1.0.0",
        entry,
    );
    expect_ok(
        fs::create_dir_all(source.join("host").join("lib")),
        "create nested module directory",
    );
    expect_ok(
        fs::write(source.join("host").join("lib").join("value.lua"), module),
        "write nested module",
    );

    let max_file_bytes = u64::try_from(manifest.len())
        .unwrap_or(u64::MAX)
        .max(u64::try_from(entry.len()).unwrap_or(u64::MAX))
        .max(u64::try_from(module.len()).unwrap_or(u64::MAX));
    let max_total_bytes =
        u64::try_from(manifest.len() + entry.len() + module.len()).unwrap_or(u64::MAX);
    let max_path_bytes = "host/lib/value.lua".len();
    let limits = PackageInstallLimits::default()
        .with_max_files(3)
        .with_max_directories(2)
        .with_max_file_bytes(max_file_bytes)
        .with_max_total_bytes(max_total_bytes)
        .with_max_depth(2)
        .with_max_path_bytes(max_path_bytes);
    let store = expect_ok(
        PackageStore::open_with_limits(&root, limits),
        "open exact-boundary store",
    );
    let installed = expect_ok(
        store.install_directory(&source),
        "install exact-boundary package",
    );
    assert_eq!(installed.id().as_str(), "freya.install.boundary");
    assert_no_hidden_entries(&root);

    let hidden_root = directory.path().join("hidden-root");
    expect_ok(
        fs::create_dir_all(&hidden_root),
        "create hidden package root",
    );
    let hidden_store = expect_ok(PackageStore::open(&hidden_root), "open hidden-entry store");
    let hidden_source = write_source_package(
        &sources,
        "hidden-directory",
        "app",
        "freya.install.hidden-directory",
        "1.0.0",
        "return {}\n",
    );
    expect_ok(
        fs::create_dir_all(hidden_source.join("host").join(".hidden")),
        "create hidden package directory",
    );
    let error = expect_install_err(
        hidden_store.install_directory(&hidden_source),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert!(error.message().contains("hidden"), "{error}");
    assert_no_hidden_entries(&hidden_root);
}

#[test]
fn installation_validates_lua_syntax_without_executing_package_code() {
    let directory = TestDirectory::new("no-exec");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let sources = directory.path().join("sources");
    let source = write_source_package(
        &sources,
        "inert",
        "app",
        "freya.install.inert",
        "1.0.0",
        "error('package code must not execute during installation')\n",
    );
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let installed = expect_ok(
        store.install_directory(&source),
        "valid syntax must install without running the entry",
    );
    assert_eq!(installed.id().as_str(), "freya.install.inert");
    let discovered = expect_ok(
        discover_packages(std::slice::from_ref(&root)),
        "discover inert package",
    );
    assert_eq!(discovered.packages().len(), 1);
}

#[test]
fn uninstall_removes_only_the_exact_package_directory_under_the_root() {
    let directory = TestDirectory::new("uninstall");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let sources = directory.path().join("sources");
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let first = write_source_package(
        &sources,
        "first",
        "app",
        "freya.install.first",
        "1.0.0",
        "return {}\n",
    );
    let second = write_source_package(
        &sources,
        "second",
        "plugin",
        "freya.install.second",
        "1.0.0",
        "return {}\n",
    );
    let first_installed = expect_ok(store.install_directory(&first), "install first");
    let second_installed = expect_ok(store.install_directory(&second), "install second");
    let outside = directory.path().join("outside");
    expect_ok(fs::create_dir_all(&outside), "create outside directory");
    expect_ok(
        fs::write(outside.join("keep.txt"), "keep"),
        "write outside sentinel",
    );

    let removed = expect_ok(
        store.uninstall(&package_id("freya.install.first")),
        "uninstall first package",
    );
    assert_eq!(removed.package_root(), first_installed.package_root());
    assert!(!first_installed.package_root().exists());
    assert!(second_installed.package_root().exists());
    assert!(root.is_dir());
    assert!(outside.join("keep.txt").is_file());
    let listed = expect_ok(store.list(), "list after uninstall");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id().as_str(), "freya.install.second");
    let error = expect_install_err(
        store.uninstall(&package_id("freya.install.first")),
        RuntimeErrorCode::PackageInstallNotFound,
    );
    assert!(error.message().contains("freya.install.first"), "{error}");
    let _error = expect_install_err(
        store.uninstall(&package_id("freya.install.unknown")),
        RuntimeErrorCode::PackageInstallNotFound,
    );
    assert_eq!(expect_ok(store.list(), "list unchanged").len(), 1);
    assert_no_hidden_entries(&root);

    let mismatched_root = directory.path().join("mismatched");
    expect_ok(
        fs::create_dir_all(&mismatched_root),
        "create mismatched root",
    );
    let mismatched = write_package(
        &mismatched_root,
        "freya.install.requested",
        &manifest_for("plugin", "freya.install.actual", "1.0.0"),
        "return {}\n",
    );
    let mismatched_store = expect_ok(
        PackageStore::open(&mismatched_root),
        "open mismatched store",
    );
    let _error = expect_install_err(
        mismatched_store.uninstall(&package_id("freya.install.requested")),
        RuntimeErrorCode::PackageInstallNotFound,
    );
    assert!(
        mismatched.is_dir(),
        "uninstall must not delete a directory whose manifest id differs"
    );
}

#[test]
fn store_rejects_sources_inside_or_containing_the_root() {
    let directory = TestDirectory::new("overlap");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let _error = expect_install_err(
        store.install_directory(&root),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    let nested = write_source_package(
        &root,
        "nested-source",
        "app",
        "freya.install.nested",
        "1.0.0",
        "return {}\n",
    );
    let _error = expect_install_err(
        store.install_directory(&nested),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert!(nested.is_dir());
    let _error = expect_install_err(
        store.install_directory(directory.path()),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert_no_hidden_entries(&root);
}

#[test]
fn store_open_rejects_unusable_roots() {
    let directory = TestDirectory::new("roots");
    let missing = directory.path().join("missing");
    let _error = expect_install_err(
        PackageStore::open(&missing),
        RuntimeErrorCode::PackageRootInvalid,
    );
    let file_root = directory.path().join("file-root");
    expect_ok(fs::write(&file_root, "not a directory"), "write file root");
    let _error = expect_install_err(
        PackageStore::open(&file_root),
        RuntimeErrorCode::PackageRootInvalid,
    );
}

#[cfg(unix)]
#[test]
fn symlinked_roots_sources_and_package_entries_are_rejected() {
    use std::os::unix::fs::symlink;

    let directory = TestDirectory::new("symlinks");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let outside = directory.path().join("outside");
    expect_ok(fs::create_dir_all(&outside), "create outside directory");
    let linked_root = directory.path().join("linked-root");
    expect_ok(symlink(&root, &linked_root), "symlink store root");
    let _error = expect_install_err(
        PackageStore::open(&linked_root),
        RuntimeErrorCode::PackageRootInvalid,
    );

    let store = expect_ok(PackageStore::open(&root), "open package store");
    let sources = directory.path().join("sources");
    let real_source = write_source_package(
        &sources,
        "real",
        "app",
        "freya.install.real",
        "1.0.0",
        "return {}\n",
    );
    let linked_source = sources.join("linked-source");
    expect_ok(symlink(&real_source, &linked_source), "symlink source root");
    let _error = expect_install_err(
        store.install_directory(&linked_source),
        RuntimeErrorCode::PackageInstallInvalid,
    );

    let linked_entry = write_source_package(
        &sources,
        "linked-entry",
        "app",
        "freya.install.linked",
        "1.0.0",
        "return {}\n",
    );
    expect_ok(
        fs::remove_file(linked_entry.join("host").join("init.lua")),
        "remove real entry",
    );
    expect_ok(
        symlink(
            outside.join("escape.lua"),
            linked_entry.join("host").join("init.lua"),
        ),
        "symlink package entry",
    );
    let error = expect_install_err(
        store.install_directory(&linked_entry),
        RuntimeErrorCode::PackageInstallInvalid,
    );
    assert!(error.message().contains("symlink"), "{error}");

    let linked_module = write_source_package(
        &sources,
        "linked-module",
        "app",
        "freya.install.linked-module",
        "1.0.0",
        "return {}\n",
    );
    expect_ok(
        symlink(
            outside.join("escape.lua"),
            linked_module.join("host").join("alias.lua"),
        ),
        "symlink package module",
    );
    let _error = expect_install_err(
        store.install_directory(&linked_module),
        RuntimeErrorCode::PackageInstallInvalid,
    );

    assert_no_hidden_entries(&root);
}

#[test]
fn concurrent_mutations_serialize_per_root_without_losing_consistency() {
    let directory = TestDirectory::new("concurrent");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let sources = directory.path().join("sources");
    let store = Arc::new(expect_ok(PackageStore::open(&root), "open package store"));

    let race_sources: Vec<PathBuf> = (0..8)
        .map(|index| {
            write_source_package(
                &sources,
                &format!("race-{index}"),
                "app",
                "freya.install.race",
                &format!("1.0.{index}"),
                "return {}\n",
            )
        })
        .collect();
    let mut handles = Vec::new();
    for source in race_sources {
        let store = Arc::clone(&store);
        handles.push(std::thread::spawn(move || store.install_directory(&source)));
    }
    let mut successes = 0usize;
    let mut conflicts = 0usize;
    for handle in handles {
        let result = match handle.join() {
            Ok(result) => result,
            Err(_) => panic!("install thread panicked"),
        };
        match result {
            Ok(_) => successes += 1,
            Err(error) => {
                assert_eq!(
                    error.code(),
                    RuntimeErrorCode::PackageInstallConflict,
                    "unexpected concurrent result: {error}"
                );
                conflicts += 1;
            }
        }
    }
    assert_eq!(successes, 1, "exactly one concurrent install must win");
    assert_eq!(conflicts, 7, "every other install must conflict cleanly");
    let listed = expect_ok(store.list(), "list after race");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id().as_str(), "freya.install.race");
    assert_no_hidden_entries(&root);

    let distinct_sources: Vec<PathBuf> = (0..4)
        .map(|index| {
            write_source_package(
                &sources,
                &format!("distinct-{index}"),
                "plugin",
                &format!("freya.install.distinct-{index}"),
                "1.0.0",
                "return {}\n",
            )
        })
        .collect();
    let mut handles = Vec::new();
    for source in distinct_sources {
        let store = Arc::clone(&store);
        handles.push(std::thread::spawn(move || store.install_directory(&source)));
    }
    for handle in handles {
        let result = match handle.join() {
            Ok(result) => result,
            Err(_) => panic!("install thread panicked"),
        };
        expect_ok(result, "distinct package install must succeed");
    }
    let listed = expect_ok(store.list(), "list after distinct installs");
    let ids: Vec<&str> = listed.iter().map(|package| package.id().as_str()).collect();
    assert_eq!(
        ids,
        [
            "freya.install.distinct-0",
            "freya.install.distinct-1",
            "freya.install.distinct-2",
            "freya.install.distinct-3",
            "freya.install.race",
        ]
    );
    assert_no_hidden_entries(&root);
}
