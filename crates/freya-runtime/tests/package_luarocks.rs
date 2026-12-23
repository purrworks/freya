//! Host-owned LuaRocks-compatible external package adapter tests.
//!
//! These integration tests drive `freya_runtime::package::LuaRocksAdapter`
//! with deterministic fake runners. They assert fail-closed unconfigured
//! behavior, pure-Lua tree mapping into the repository package layout,
//! App Managed package-local module loading, replace/uninstall parity with
//! local installs, rejection of native/bytecode/rockspec/symlink/escape trees,
//! structured runner error mapping with staging cleanup, bounds and per-root
//! mutation serialization without blocking distinct roots.

use std::fmt;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use freya_runtime::{
    discover_packages, HostValue, LuaRocksAdapter, LuaRocksError, LuaRocksErrorCode,
    LuaRocksRequest, LuaRocksRunner, PackageId, PackageInstallLimits, PackageReplacePolicy,
    PackageStore, Runtime, RuntimeError, RuntimeErrorCode,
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

fn expect_runtime_code<T>(result: Result<T, RuntimeError>, code: RuntimeErrorCode) -> RuntimeError {
    let error = expect_err(result);
    assert_eq!(error.code(), code, "unexpected error: {error}");
    assert!(!error.message().is_empty(), "message must not be empty");
    error
}

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-package-luarocks-{label}-{}-{counter}",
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

fn manifest_for(id: &str, version: &str) -> String {
    format!(
        "schema = \"manifest/v1\"\nid = \"{id}\"\nkind = \"app\"\nversion = \"{version}\"\napi_version = 1\nengine = \"lua5.4\"\nentry = \"host/init.lua\"\n"
    )
}

fn rock_files(id: &str, version: &str) -> Vec<(String, Vec<u8>)> {
    vec![
        ("app.toml".to_owned(), manifest_for(id, version).into_bytes()),
        (
            "host/init.lua".to_owned(),
            b"local value = require(\"rocklib.value\")\nfreya.app.command(\"probe\", function()\n    return { value = value.value }\nend)\n"
                .to_vec(),
        ),
        (
            "lua/rocklib/value.lua".to_owned(),
            b"return { value = \"from-luarocks\" }\n".to_vec(),
        ),
    ]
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

struct TreeRunner {
    files: Vec<(String, Vec<u8>)>,
    directories: Vec<String>,
    requests: Mutex<Vec<(String, Option<String>)>>,
}

impl TreeRunner {
    fn new(files: Vec<(String, Vec<u8>)>) -> Self {
        Self {
            files,
            directories: Vec::new(),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn with_directories(mut self, directories: &[&str]) -> Self {
        self.directories = directories
            .iter()
            .map(|directory| (*directory).to_owned())
            .collect();
        self
    }

    fn recorded_requests(&self) -> Vec<(String, Option<String>)> {
        match self.requests.lock() {
            Ok(requests) => requests.clone(),
            Err(_) => panic!("runner request lock poisoned"),
        }
    }
}

impl LuaRocksRunner for TreeRunner {
    fn materialize(&self, request: &LuaRocksRequest, staging: &Path) -> Result<(), LuaRocksError> {
        let metadata = fs::symlink_metadata(staging).map_err(|error| {
            LuaRocksError::new(
                LuaRocksErrorCode::IoFailed,
                format!("staging directory is unavailable: {error}"),
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(LuaRocksError::new(
                LuaRocksErrorCode::IoFailed,
                "staging must be a real directory",
            ));
        }
        match self.requests.lock() {
            Ok(mut requests) => requests.push((
                request.package().to_owned(),
                request.version().map(str::to_owned),
            )),
            Err(_) => {
                return Err(LuaRocksError::new(
                    LuaRocksErrorCode::Failed,
                    "request lock poisoned",
                ))
            }
        }
        for directory in &self.directories {
            fs::create_dir_all(staging.join(directory)).map_err(|error| {
                LuaRocksError::new(
                    LuaRocksErrorCode::IoFailed,
                    format!("cannot create staged directory: {error}"),
                )
            })?;
        }
        for (relative, content) in &self.files {
            let path = staging.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    LuaRocksError::new(
                        LuaRocksErrorCode::IoFailed,
                        format!("cannot create staged parent directory: {error}"),
                    )
                })?;
            }
            fs::write(&path, content).map_err(|error| {
                LuaRocksError::new(
                    LuaRocksErrorCode::IoFailed,
                    format!("cannot write staged file: {error}"),
                )
            })?;
        }
        Ok(())
    }
}

struct ErrorRunner {
    code: LuaRocksErrorCode,
    write_partial: bool,
}

impl LuaRocksRunner for ErrorRunner {
    fn materialize(&self, _request: &LuaRocksRequest, staging: &Path) -> Result<(), LuaRocksError> {
        if self.write_partial {
            let _ = fs::write(staging.join("partial.tmp"), "partial materialization");
        }
        Err(LuaRocksError::new(
            self.code,
            "simulated host runner failure",
        ))
    }
}

fn request(package: &str) -> LuaRocksRequest {
    expect_ok(LuaRocksRequest::new(package), "valid LuaRocks request")
}

#[test]
fn unconfigured_luarocks_adapter_fails_closed_before_store_side_effects() {
    let directory = TestDirectory::new("unconfigured");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let adapter = LuaRocksAdapter::unconfigured();
    assert!(!adapter.is_configured());
    let request = request("rocklib");
    let error = expect_runtime_code(
        adapter.install(&store, &request),
        RuntimeErrorCode::LuaRocksUnavailable,
    );
    assert!(error.message().contains("runner"), "{error}");
    let default_adapter = LuaRocksAdapter::default();
    assert!(!default_adapter.is_configured());
    let _error = expect_runtime_code(
        default_adapter.install_with_policy(
            &store,
            &request,
            PackageReplacePolicy::AllowNewerVersion,
        ),
        RuntimeErrorCode::LuaRocksUnavailable,
    );
    assert_no_hidden_entries(&root);
    assert!(expect_ok(store.list(), "list store").is_empty());
}

#[test]
fn configured_runner_maps_normalized_pure_lua_tree_and_installed_package_loads_under_app_managed_module_loader(
) {
    let directory = TestDirectory::new("vertical");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let runner = Arc::new(TreeRunner::new(rock_files(
        "freya.luarocks.sample",
        "1.0.0",
    )));
    let adapter = LuaRocksAdapter::with_runner(runner.clone());
    assert!(adapter.is_configured());
    let request = expect_ok(
        request("rocklib").with_version("1.0.0"),
        "add request version",
    );
    let installed = expect_ok(
        adapter.install(&store, &request),
        "install LuaRocks package",
    );
    assert_eq!(installed.id().as_str(), "freya.luarocks.sample");
    assert_eq!(installed.version().as_str(), "1.0.0");
    assert_eq!(
        installed.package_root(),
        store.root().join("freya.luarocks.sample")
    );
    assert!(installed.package_root().join("app.toml").is_file());
    assert!(installed
        .package_root()
        .join("host")
        .join("init.lua")
        .is_file());
    assert!(installed
        .package_root()
        .join("rocklib")
        .join("value.lua")
        .is_file());
    assert!(
        !installed.package_root().join("lua").exists(),
        "LuaRocks lua/ directory must be mapped to package-root module paths"
    );
    assert_eq!(
        runner.recorded_requests(),
        vec![("rocklib".to_owned(), Some("1.0.0".to_owned()))]
    );
    assert_no_hidden_entries(&root);

    let discovered = expect_ok(
        discover_packages(std::slice::from_ref(&root)),
        "discover installed LuaRocks package",
    );
    assert_eq!(discovered.packages().len(), 1);
    let bundle = expect_ok(
        discovered.assemble_bundle(&expect_ok(
            PackageId::new("freya.luarocks.sample"),
            "package id",
        )),
        "assemble LuaRocks app bundle",
    );
    let runtime = Runtime::without_provider();
    let (app_package, plugin_packages) = bundle.launch_packages();
    let instance = expect_ok(
        block_on(runtime.start_app(app_package, plugin_packages)),
        "start LuaRocks app",
    );
    let outcome = expect_ok(
        block_on(runtime.run(&instance, "probe", HostValue::Null)),
        "run LuaRocks app command",
    );
    assert_eq!(
        outcome.value().get("value"),
        Some(&HostValue::String("from-luarocks".to_owned()))
    );
    let _report = expect_ok(block_on(runtime.stop_app(&instance)), "stop app");

    let _removed = expect_ok(
        store.uninstall(&expect_ok(
            PackageId::new("freya.luarocks.sample"),
            "package id",
        )),
        "uninstall LuaRocks package",
    );
    let discovered = expect_ok(
        discover_packages(std::slice::from_ref(&root)),
        "discovery reflects LuaRocks uninstall",
    );
    assert!(discovered.packages().is_empty());
    assert_no_hidden_entries(&root);
}

#[test]
fn configured_runner_update_and_uninstall_reuse_the_store_replace_policy() {
    let directory = TestDirectory::new("update");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let id = "freya.luarocks.update";

    let first_runner = Arc::new(TreeRunner::new(rock_files(id, "1.0.0")));
    let first_adapter = LuaRocksAdapter::with_runner(first_runner);
    let _first = expect_ok(
        first_adapter.install(&store, &request("update")),
        "install LuaRocks v1",
    );

    let second_runner = Arc::new(TreeRunner::new(rock_files(id, "2.0.0")));
    let second_adapter = LuaRocksAdapter::with_runner(second_runner);
    let _conflict = expect_runtime_code(
        second_adapter.install(&store, &request("update")),
        RuntimeErrorCode::PackageInstallConflict,
    );
    let upgraded = expect_ok(
        second_adapter.install_with_policy(
            &store,
            &request("update"),
            PackageReplacePolicy::AllowNewerVersion,
        ),
        "replace LuaRocks package with newer version",
    );
    assert_eq!(upgraded.version().as_str(), "2.0.0");
    let looked_up = expect_ok(
        store.lookup(&expect_ok(PackageId::new(id), "package id")),
        "lookup LuaRocks package",
    );
    assert_eq!(
        looked_up.map(|package| package.version().as_str().to_owned()),
        Some("2.0.0".to_owned())
    );
    let _removed = expect_ok(
        store.uninstall(&expect_ok(PackageId::new(id), "package id")),
        "uninstall LuaRocks package",
    );
    let _not_found = expect_runtime_code(
        store.uninstall(&expect_ok(PackageId::new(id), "package id")),
        RuntimeErrorCode::PackageInstallNotFound,
    );
    assert_no_hidden_entries(&root);
}

type InvalidTreeCase<'a> = (&'a str, Vec<(String, Vec<u8>)>, Vec<&'a str>);

#[test]
fn invalid_luarocks_trees_are_rejected_and_clean_staging() {
    let directory = TestDirectory::new("invalid-trees");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let baseline_runner = Arc::new(TreeRunner::new(rock_files(
        "freya.luarocks.baseline",
        "1.0.0",
    )));
    let baseline_adapter = LuaRocksAdapter::with_runner(baseline_runner);
    let _baseline = expect_ok(
        baseline_adapter.install(&store, &request("baseline")),
        "install LuaRocks baseline",
    );

    let valid_manifest = manifest_for("freya.luarocks.invalid", "1.0.0");
    let mut cases: Vec<InvalidTreeCase<'_>> = Vec::new();
    cases.push((
        "missing manifest",
        vec![
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.lua".to_owned(), b"return {}\n".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "wrong manifest entry",
        vec![
            (
                "app.toml".to_owned(),
                manifest_for("freya.luarocks.invalid", "1.0.0")
                    .replace("\"host/init.lua\"", "\"lua/rock.lua\"")
                    .into_bytes(),
            ),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.lua".to_owned(), b"return {}\n".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "invalid Lua module",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.lua".to_owned(), b"local broken = \n".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "bytecode module",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.lua".to_owned(), b"\x1bLuaS\x00\n".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "native lib directory",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.lua".to_owned(), b"return {}\n".to_vec()),
            ("lib/rock.so".to_owned(), b"native".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "native lua artifact",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.so".to_owned(), b"native".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "rockspec file",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.lua".to_owned(), b"return {}\n".to_vec()),
            ("rock-1.0-1.rockspec".to_owned(), b"return {}".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "source directory outside lua",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.lua".to_owned(), b"return {}\n".to_vec()),
            ("src/rock.lua".to_owned(), b"return {}\n".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "extra host entry",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("host/extra.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.lua".to_owned(), b"return {}\n".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "module colliding with entry",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/rock.lua".to_owned(), b"return {}\n".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "invalid module segment",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/bad.name.lua".to_owned(), b"return {}\n".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "hidden module",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
            ("lua/.hidden.lua".to_owned(), b"return {}\n".to_vec()),
        ],
        Vec::new(),
    ));
    cases.push((
        "empty lua directory",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("host/init.lua".to_owned(), b"return {}\n".to_vec()),
        ],
        vec!["lua"],
    ));
    cases.push((
        "missing entry",
        vec![
            ("app.toml".to_owned(), valid_manifest.clone().into_bytes()),
            ("lua/rock.lua".to_owned(), b"return {}\n".to_vec()),
        ],
        Vec::new(),
    ));

    for (name, files, directories) in cases {
        let runner = Arc::new(TreeRunner::new(files).with_directories(&directories));
        let adapter = LuaRocksAdapter::with_runner(runner);
        let error = expect_runtime_code(
            adapter.install(&store, &request("invalid")),
            RuntimeErrorCode::LuaRocksRejected,
        );
        assert!(!error.message().is_empty(), "case `{name}` message");
        assert_no_hidden_entries(&root);
        let entries: Vec<String> = expect_ok(fs::read_dir(&root), "read root")
            .map(|entry| {
                let entry = expect_ok(entry, "root entry");
                match entry.file_name().into_string() {
                    Ok(name) => name,
                    Err(_) => panic!("root entry must be UTF-8"),
                }
            })
            .collect();
        assert_eq!(
            entries,
            vec!["freya.luarocks.baseline".to_owned()],
            "invalid LuaRocks case `{name}` must not change the root"
        );
        let baseline = expect_ok(
            store.lookup(&expect_ok(
                PackageId::new("freya.luarocks.baseline"),
                "baseline id",
            )),
            "lookup baseline",
        );
        assert_eq!(
            baseline.map(|package| package.version().as_str().to_owned()),
            Some("1.0.0".to_owned())
        );
    }
}

#[test]
fn luarocks_tree_limits_are_enforced() {
    let directory = TestDirectory::new("limits");
    let source_files = rock_files("freya.luarocks.limits", "1.0.0");
    let cases = [
        PackageInstallLimits::default().with_max_files(2),
        PackageInstallLimits::default().with_max_directories(2),
        PackageInstallLimits::default().with_max_depth(1),
        PackageInstallLimits::default().with_max_file_bytes(16),
        PackageInstallLimits::default().with_max_total_bytes(32),
        PackageInstallLimits::default().with_max_path_bytes(4),
    ];
    for (index, limits) in cases.into_iter().enumerate() {
        let root = directory.path().join(format!("plugins-{index}"));
        expect_ok(fs::create_dir_all(&root), "create package root");
        let store = expect_ok(
            PackageStore::open_with_limits(&root, limits),
            "open bounded store",
        );
        let runner = Arc::new(TreeRunner::new(source_files.clone()));
        let adapter = LuaRocksAdapter::with_runner(runner);
        let _error = expect_runtime_code(
            adapter.install(&store, &request("limits")),
            RuntimeErrorCode::LuaRocksRejected,
        );
        assert_no_hidden_entries(&root);
        assert!(expect_ok(store.list(), "list bounded store").is_empty());
    }
}

#[test]
fn runner_failures_are_structured_and_clean_partial_staging() {
    let directory = TestDirectory::new("runner-errors");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let store = expect_ok(PackageStore::open(&root), "open package store");
    let cases = [
        (
            LuaRocksErrorCode::Unavailable,
            RuntimeErrorCode::LuaRocksUnavailable,
        ),
        (
            LuaRocksErrorCode::InvalidRequest,
            RuntimeErrorCode::LuaRocksRejected,
        ),
        (
            LuaRocksErrorCode::Rejected,
            RuntimeErrorCode::LuaRocksRejected,
        ),
        (
            LuaRocksErrorCode::NotFound,
            RuntimeErrorCode::LuaRocksRejected,
        ),
        (
            LuaRocksErrorCode::Timeout,
            RuntimeErrorCode::LuaRocksTimeout,
        ),
        (
            LuaRocksErrorCode::Cancelled,
            RuntimeErrorCode::LuaRocksCancelled,
        ),
        (
            LuaRocksErrorCode::Revoked,
            RuntimeErrorCode::LuaRocksRevoked,
        ),
        (
            LuaRocksErrorCode::OutputLimitExceeded,
            RuntimeErrorCode::LuaRocksFailed,
        ),
        (
            LuaRocksErrorCode::IoFailed,
            RuntimeErrorCode::LuaRocksFailed,
        ),
        (LuaRocksErrorCode::Failed, RuntimeErrorCode::LuaRocksFailed),
    ];
    for (runner_code, runtime_code) in cases {
        let runner = Arc::new(ErrorRunner {
            code: runner_code,
            write_partial: true,
        });
        let adapter = LuaRocksAdapter::with_runner(runner);
        let error = expect_runtime_code(adapter.install(&store, &request("failing")), runtime_code);
        assert!(
            error.message().contains(runner_code.as_str()),
            "runner code must be preserved in the diagnostic: {error}"
        );
        assert_no_hidden_entries(&root);
        assert!(expect_ok(store.list(), "list store").is_empty());
    }
    let structured = LuaRocksError::new(LuaRocksErrorCode::Timeout, "deadline exceeded");
    assert_eq!(structured.code(), LuaRocksErrorCode::Timeout);
    assert_eq!(structured.message(), "deadline exceeded");
    assert!(structured.to_string().contains("LUAROCKS_TIMEOUT"));
}

#[test]
fn luarocks_request_rejects_paths_and_invalid_tokens() {
    let _invalid = expect_runtime_code(
        LuaRocksRequest::new("../escape"),
        RuntimeErrorCode::InvalidArgument,
    );
    let _invalid = expect_runtime_code(
        LuaRocksRequest::new("bad/name"),
        RuntimeErrorCode::InvalidArgument,
    );
    let _invalid = expect_runtime_code(LuaRocksRequest::new(""), RuntimeErrorCode::InvalidArgument);
    let valid = expect_ok(LuaRocksRequest::new("rocklib"), "valid request");
    assert_eq!(valid.package(), "rocklib");
    assert_eq!(valid.version(), None);
    let _invalid = expect_runtime_code(
        valid.clone().with_version(""),
        RuntimeErrorCode::InvalidArgument,
    );
    let _invalid = expect_runtime_code(
        valid.clone().with_version("1.0 0"),
        RuntimeErrorCode::InvalidArgument,
    );
    let versioned = expect_ok(valid.with_version("1.0-1"), "valid version");
    assert_eq!(versioned.package(), "rocklib");
    assert_eq!(versioned.version(), Some("1.0-1"));
}

#[cfg(unix)]
#[test]
fn symlinked_luarocks_entries_and_replaced_staging_are_rejected_without_touching_outside() {
    use std::os::unix::fs::symlink;

    let directory = TestDirectory::new("symlinks");
    let root = directory.path().join("plugins");
    expect_ok(fs::create_dir_all(&root), "create package root");
    let outside = directory.path().join("outside");
    expect_ok(fs::create_dir_all(&outside), "create outside directory");
    expect_ok(
        fs::write(outside.join("sentinel.lua"), "return 'outside'\n"),
        "write outside sentinel",
    );
    let store = expect_ok(PackageStore::open(&root), "open package store");

    struct LinkedTreeRunner {
        outside: PathBuf,
        replace_staging: bool,
    }
    impl LuaRocksRunner for LinkedTreeRunner {
        fn materialize(
            &self,
            _request: &LuaRocksRequest,
            staging: &Path,
        ) -> Result<(), LuaRocksError> {
            if self.replace_staging {
                fs::remove_dir(staging).map_err(|error| {
                    LuaRocksError::new(
                        LuaRocksErrorCode::IoFailed,
                        format!("cannot remove staging: {error}"),
                    )
                })?;
                return symlink(&self.outside, staging).map_err(|error| {
                    LuaRocksError::new(
                        LuaRocksErrorCode::IoFailed,
                        format!("cannot symlink staging: {error}"),
                    )
                });
            }
            for (relative, content) in rock_files("freya.luarocks.linked", "1.0.0") {
                let path = staging.join(relative);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        LuaRocksError::new(
                            LuaRocksErrorCode::IoFailed,
                            format!("cannot create staging parent: {error}"),
                        )
                    })?;
                }
                fs::write(&path, content).map_err(|error| {
                    LuaRocksError::new(
                        LuaRocksErrorCode::IoFailed,
                        format!("cannot write staged file: {error}"),
                    )
                })?;
            }
            symlink(
                self.outside.join("sentinel.lua"),
                staging.join("lua").join("linked.lua"),
            )
            .map_err(|error| {
                LuaRocksError::new(
                    LuaRocksErrorCode::IoFailed,
                    format!("cannot create staged symlink: {error}"),
                )
            })
        }
    }

    let linked_adapter = LuaRocksAdapter::with_runner(Arc::new(LinkedTreeRunner {
        outside: outside.clone(),
        replace_staging: false,
    }));
    let error = expect_runtime_code(
        linked_adapter.install(&store, &request("linked")),
        RuntimeErrorCode::LuaRocksRejected,
    );
    assert!(error.message().contains("symlink"), "{error}");
    assert!(outside.join("sentinel.lua").is_file());
    assert_no_hidden_entries(&root);

    let replaced_adapter = LuaRocksAdapter::with_runner(Arc::new(LinkedTreeRunner {
        outside: outside.clone(),
        replace_staging: true,
    }));
    let _error = expect_runtime_code(
        replaced_adapter.install(&store, &request("linked")),
        RuntimeErrorCode::LuaRocksRejected,
    );
    assert!(
        outside.join("sentinel.lua").is_file(),
        "cleanup must remove a replaced staging symlink without touching its target"
    );
    assert_no_hidden_entries(&root);
    assert!(expect_ok(store.list(), "list store").is_empty());
}

#[test]
fn mutations_serialize_per_root_without_blocking_distinct_roots() {
    let directory = TestDirectory::new("concurrency");
    let root_a = directory.path().join("plugins-a");
    let root_b = directory.path().join("plugins-b");
    expect_ok(fs::create_dir_all(&root_a), "create root a");
    expect_ok(fs::create_dir_all(&root_b), "create root b");
    let store_a = expect_ok(PackageStore::open(&root_a), "open store a");
    let store_b = expect_ok(PackageStore::open(&root_b), "open store b");

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let files = rock_files("freya.luarocks.blocking", "1.0.0");

    struct BlockingRunner {
        files: Vec<(String, Vec<u8>)>,
        entered: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }
    impl LuaRocksRunner for BlockingRunner {
        fn materialize(
            &self,
            _request: &LuaRocksRequest,
            staging: &Path,
        ) -> Result<(), LuaRocksError> {
            {
                let guard = match self.entered.lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        return Err(LuaRocksError::new(
                            LuaRocksErrorCode::Failed,
                            "entered lock poisoned",
                        ))
                    }
                };
                if let Some(sender) = guard.as_ref() {
                    let _ = sender.send(());
                }
            }
            let receiver = match self.release.lock() {
                Ok(mut guard) => guard.take(),
                Err(_) => {
                    return Err(LuaRocksError::new(
                        LuaRocksErrorCode::Failed,
                        "release lock poisoned",
                    ))
                }
            };
            if let Some(receiver) = receiver {
                if receiver.recv().is_err() {
                    return Err(LuaRocksError::new(
                        LuaRocksErrorCode::Cancelled,
                        "release signal was lost",
                    ));
                }
            }
            for (relative, content) in &self.files {
                let path = staging.join(relative);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        LuaRocksError::new(
                            LuaRocksErrorCode::IoFailed,
                            format!("cannot create staging parent: {error}"),
                        )
                    })?;
                }
                fs::write(&path, content).map_err(|error| {
                    LuaRocksError::new(
                        LuaRocksErrorCode::IoFailed,
                        format!("cannot write staged file: {error}"),
                    )
                })?;
            }
            Ok(())
        }
    }

    let blocking_runner = Arc::new(BlockingRunner {
        files: files.clone(),
        entered: Mutex::new(Some(entered_tx)),
        release: Mutex::new(Some(release_rx)),
    });
    let blocking_adapter = LuaRocksAdapter::with_runner(blocking_runner);
    let blocking_request = request("blocking");
    let first_store = store_a.clone();
    let first_thread =
        std::thread::spawn(move || blocking_adapter.install(&first_store, &blocking_request));
    expect_ok(
        entered_rx.recv_timeout(Duration::from_secs(5)),
        "blocking runner entered",
    );

    let source_b = directory.path().join("source-b");
    expect_ok(fs::create_dir_all(source_b.join("host")), "create source b");
    expect_ok(
        fs::write(
            source_b.join("app.toml"),
            "schema = \"manifest/v1\"\nid = \"freya.install.other-root\"\nkind = \"plugin\"\nversion = \"1.0.0\"\napi_version = 1\nengine = \"lua5.4\"\nentry = \"host/init.lua\"\n",
        ),
        "write source b manifest",
    );
    expect_ok(
        fs::write(source_b.join("host").join("init.lua"), "return {}\n"),
        "write source b entry",
    );
    let (other_tx, other_rx) = mpsc::channel();
    let second_store = store_b.clone();
    let other_source = source_b.clone();
    let _other_thread = std::thread::spawn(move || {
        let result = second_store.install_directory(&other_source);
        let _ = other_tx.send(result);
    });
    let other_result = match other_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => expect_ok(
            result,
            "distinct root install must complete while root a is blocked",
        ),
        Err(error) => panic!("distinct root install was blocked: {error}"),
    };
    assert_eq!(other_result.id().as_str(), "freya.install.other-root");

    let same_source = directory.path().join("source-same");
    expect_ok(
        fs::create_dir_all(same_source.join("host")),
        "create source same",
    );
    expect_ok(
        fs::write(
            same_source.join("app.toml"),
            "schema = \"manifest/v1\"\nid = \"freya.luarocks.blocking\"\nkind = \"app\"\nversion = \"1.0.0\"\napi_version = 1\nengine = \"lua5.4\"\nentry = \"host/init.lua\"\n",
        ),
        "write same root source manifest",
    );
    expect_ok(
        fs::write(same_source.join("host").join("init.lua"), "return {}\n"),
        "write same root source entry",
    );
    let (same_tx, same_rx) = mpsc::channel();
    let same_store = store_a.clone();
    let same_source_thread = same_source.clone();
    let _same_thread = std::thread::spawn(move || {
        let result = same_store.install_directory(&same_source_thread);
        let _ = same_tx.send(result);
    });
    let same_root_completed_while_blocked = match same_rx.recv_timeout(Duration::from_millis(200)) {
        Ok(_) => true,
        Err(RecvTimeoutError::Timeout) => false,
        Err(RecvTimeoutError::Disconnected) => panic!("same-root install channel disconnected"),
    };
    assert!(
        !same_root_completed_while_blocked,
        "same-root install must wait for the per-root mutation lock"
    );

    expect_ok(release_tx.send(()), "release blocking runner");
    let blocked_result = match first_thread.join() {
        Ok(result) => result,
        Err(_) => panic!("blocking install thread panicked"),
    };
    let blocking_installed = expect_ok(blocked_result, "blocking root install completes");
    assert_eq!(blocking_installed.id().as_str(), "freya.luarocks.blocking");
    let same_root_result = match same_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => result,
        Err(error) => panic!("same-root install did not finish after release: {error}"),
    };
    let _conflict = expect_runtime_code(same_root_result, RuntimeErrorCode::PackageInstallConflict);
    assert_no_hidden_entries(&root_a);
    assert_no_hidden_entries(&root_b);
    let _joint = match _same_thread.join() {
        Ok(()) => Ok(()),
        Err(_) => Err("same-root install thread panicked"),
    };
    expect_ok(_joint, "same-root thread joins");
    let _joint = match _other_thread.join() {
        Ok(()) => Ok(()),
        Err(_) => Err("distinct-root install thread panicked"),
    };
    expect_ok(_joint, "distinct-root thread joins");
}
