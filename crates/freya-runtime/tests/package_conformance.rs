//! Repository Lua package layout and conformance harness tests.
//!
//! These integration tests drive the reusable harness in
//! `tests/support/package_conformance.rs`. They assert that the documented
//! repository package roots exist with their layout convention, that the
//! tracked fixture packages are found and validated, and that malformed
//! manifests, missing or escaping entries, symlink escapes, duplicate package
//! ids, stray root entries and an empty package-root scan are rejected.
//!
//! The runtime package discovery API in `freya_runtime::package` mirrors these
//! layout rules; this harness remains an independent test oracle that parses
//! manifests, confines paths and syntax-checks Lua sources without executing
//! package code.

#[path = "support/package_conformance.rs"]
mod package_conformance;

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use freya_runtime::{PackageInstallLimits, PackageKind};
use package_conformance::{
    scan_package_root, scan_repository_package_roots, validate_package_directory, ConformanceError,
    ConformanceErrorKind, PACKAGE_MANIFEST_FILE, PACKAGE_ROOT_README, REPOSITORY_PACKAGE_ROOTS,
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_error<T>(
    result: Result<T, ConformanceError>,
    kind: ConformanceErrorKind,
    context: &str,
) -> ConformanceError {
    let error = match result {
        Ok(_) => panic!("{context}: expected a conformance error"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), kind, "{context}: unexpected kind: {error}");
    assert!(!error.message().is_empty(), "{context}: empty message");
    error
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn fixture_packages_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("packages")
}

const VALID_APP_MANIFEST: &str = r#"schema = "manifest/v1"
id = "freya.conformance.temp-app"
kind = "app"
version = "0.1.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
"#;

const VALID_PLUGIN_MANIFEST: &str = r#"schema = "manifest/v1"
id = "freya.conformance.temp-plugin"
kind = "plugin"
version = "0.1.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
"#;

const VALID_SKILL_MANIFEST: &str = r#"schema = "manifest/v1"
id = "freya.conformance.temp-skill"
kind = "skill"
version = "0.1.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
"#;

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-package-conformance-{label}-{}-{counter}",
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

fn write_package(root: &Path, manifest: &str, entry: &str) {
    expect_ok(fs::create_dir_all(root.join("host")), "create package host");
    expect_ok(
        fs::write(root.join(PACKAGE_MANIFEST_FILE), manifest),
        "write manifest",
    );
    expect_ok(
        fs::write(root.join("host").join("init.lua"), entry),
        "write entry",
    );
}

fn write_repository_readmes(root: &Path) {
    for name in REPOSITORY_PACKAGE_ROOTS {
        let package_root = root.join(name);
        expect_ok(fs::create_dir_all(&package_root), "create repository root");
        expect_ok(
            fs::write(
                package_root.join(PACKAGE_ROOT_README),
                format!("# {name}\n\nRepository package root.\n"),
            ),
            "write package root README",
        );
    }
}

#[test]
fn repository_package_roots_exist_with_readmes_and_conforming_packages() {
    let report = expect_ok(
        scan_repository_package_roots(&workspace_root()),
        "repository package roots must conform",
    );
    assert_eq!(
        report.roots().len(),
        REPOSITORY_PACKAGE_ROOTS.len(),
        "every documented repository package root must be scanned"
    );
    for (root, expected_name) in report.roots().iter().zip(REPOSITORY_PACKAGE_ROOTS) {
        assert!(root.is_dir(), "{} must be a directory", root.display());
        assert_eq!(
            root.file_name().and_then(|name| name.to_str()),
            Some(expected_name)
        );
        let readme = expect_ok(
            fs::read_to_string(root.join(PACKAGE_ROOT_README)),
            "package root README must be readable",
        );
        assert!(
            readme.contains("app.toml"),
            "{} README must document the package layout",
            root.display()
        );
    }
    for package in report.packages() {
        assert!(
            package
                .entry()
                .as_path()
                .starts_with(package.package_root()),
            "{} entry must stay confined to the package root",
            package.id()
        );
    }
    let default_loop = report
        .packages()
        .iter()
        .find(|package| package.id().as_str() == "freya.default-loop")
        .unwrap_or_else(|| {
            panic!(
                "the built-in freya.default-loop package must be discovered under bundles/: {:?}",
                report
                    .packages()
                    .iter()
                    .map(|package| package.id().as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(default_loop.kind(), PackageKind::Plugin);
    assert_eq!(default_loop.manifest().entry().as_str(), "host/init.lua");
    assert!(
        default_loop
            .lua_sources()
            .iter()
            .any(|path| path.ends_with("host/lib/loop.lua")),
        "the default loop package-local module must be syntax-checked"
    );
    let subagent = report
        .packages()
        .iter()
        .find(|package| package.id().as_str() == "freya.subagent")
        .unwrap_or_else(|| {
            panic!(
                "the built-in freya.subagent package must be discovered under bundles/: {:?}",
                report
                    .packages()
                    .iter()
                    .map(|package| package.id().as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(subagent.kind(), PackageKind::Plugin);
    assert_eq!(subagent.manifest().entry().as_str(), "host/init.lua");
    assert_eq!(
        subagent.manifest().metadata().title(),
        Some("Freya subagent")
    );
    assert!(
        subagent
            .lua_sources()
            .iter()
            .any(|path| path.ends_with("host/lib/subagent.lua")),
        "the subagent orchestration module must be syntax-checked"
    );
    assert!(
        subagent
            .lua_sources()
            .iter()
            .any(|path| path.ends_with("host/lib/spec.lua")),
        "the subagent spec validation module must be syntax-checked"
    );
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
    assert!(subagent
        .manifest()
        .declarations()
        .services()
        .iter()
        .any(|service| service.name() == "freya.subagent"));
    let chat = report
        .packages()
        .iter()
        .find(|package| package.id().as_str() == "freya.chat")
        .unwrap_or_else(|| {
            panic!(
                "the built-in freya.chat package must be discovered under bundles/: {:?}",
                report
                    .packages()
                    .iter()
                    .map(|package| package.id().as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(chat.kind(), PackageKind::App);
    assert_eq!(chat.manifest().entry().as_str(), "host/init.lua");
    assert_eq!(chat.manifest().metadata().title(), Some("Freya Chat"));
    assert!(
        chat.lua_sources()
            .iter()
            .any(|path| path.ends_with("host/lib/chat.lua")),
        "the chat app policy module must be syntax-checked"
    );
    assert!(
        chat.lua_sources()
            .iter()
            .any(|path| path.ends_with("host/lib/transcript.lua")),
        "the chat transcript module must be syntax-checked"
    );
    let chat_ui = chat
        .manifest()
        .ui()
        .unwrap_or_else(|| panic!("the chat app manifest must declare ui/v1"));
    assert_eq!(chat_ui.protocol_version().as_str(), "ui/v1");
    assert!(chat_ui.declares_slot(freya_runtime::UiSlot::Main));
    assert!(chat
        .manifest()
        .requires()
        .iter()
        .any(|service| service.as_str() == "freya.default_loop"));
    let automation = report
        .packages()
        .iter()
        .find(|package| package.id().as_str() == "freya.automation")
        .unwrap_or_else(|| {
            panic!(
                "the built-in freya.automation package must be discovered under bundles/: {:?}",
                report
                    .packages()
                    .iter()
                    .map(|package| package.id().as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(automation.kind(), PackageKind::App);
    assert_eq!(automation.manifest().entry().as_str(), "host/init.lua");
    assert_eq!(
        automation.manifest().metadata().title(),
        Some("Freya Automation")
    );
    assert!(
        automation
            .lua_sources()
            .iter()
            .any(|path| path.ends_with("host/lib/automation.lua")),
        "the automation app policy module must be syntax-checked"
    );
    assert!(
        automation
            .lua_sources()
            .iter()
            .any(|path| path.ends_with("host/lib/operations.lua")),
        "the automation operations module must be syntax-checked"
    );
    let automation_ui = automation
        .manifest()
        .ui()
        .unwrap_or_else(|| panic!("the automation app manifest must declare ui/v1"));
    assert_eq!(automation_ui.protocol_version().as_str(), "ui/v1");
    assert!(automation_ui.declares_slot(freya_runtime::UiSlot::Main));
    assert!(
        automation.manifest().requires().is_empty(),
        "the second reference app must be independent of every private plugin"
    );
    assert!(
        automation.manifest().provides().is_empty(),
        "an app package provides no plugin service"
    );
    assert!(
        automation.manifest().capabilities().is_empty(),
        "the automation app requests no capability"
    );
    assert!(
        automation.manifest().config().settings().is_empty(),
        "the automation app declares no config schema by default"
    );
    let command_names: Vec<&str> = automation
        .manifest()
        .declarations()
        .commands()
        .iter()
        .map(|command| command.name())
        .collect();
    assert_eq!(
        command_names,
        ["cancel", "clear", "list", "refresh", "submit"]
    );
}

#[test]
fn tracked_fixture_packages_are_found_and_pass_every_check() {
    let packages = expect_ok(
        scan_package_root(&fixture_packages_root()),
        "fixture package root must conform",
    );
    assert_eq!(
        packages.len(),
        3,
        "fixture scan must find the tracked app, plugin and skill fixtures"
    );
    let ids: Vec<&str> = packages
        .iter()
        .map(|package| package.id().as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "freya.conformance.sample-app",
            "freya.conformance.sample-plugin",
            "freya.conformance.sample-skill",
        ]
    );
    let kinds: Vec<PackageKind> = packages.iter().map(|package| package.kind()).collect();
    assert_eq!(
        kinds,
        [PackageKind::App, PackageKind::Plugin, PackageKind::Skill]
    );
    for package in &packages {
        assert!(package.package_root().join(PACKAGE_MANIFEST_FILE).is_file());
        assert_eq!(package.manifest().entry().as_str(), "host/init.lua");
        assert!(package
            .entry()
            .as_path()
            .starts_with(package.package_root()));
        assert!(
            package
                .lua_sources()
                .contains(&package.entry().as_path().to_path_buf()),
            "{} entry must be syntax-checked",
            package.id()
        );
    }
    let app = match packages.first() {
        Some(app) => app,
        None => panic!("sample app fixture must be found"),
    };
    assert!(
        app.lua_sources()
            .iter()
            .any(|path| path.ends_with("host/lib/greeting.lua")),
        "the optional package-local module must be syntax-checked"
    );

    let single = expect_ok(
        validate_package_directory(&fixture_packages_root().join("sample-plugin")),
        "a single fixture package directory must validate",
    );
    assert_eq!(single.kind(), PackageKind::Plugin);
}

#[test]
fn malformed_manifests_and_missing_manifests_are_rejected() {
    let directory = TestDirectory::new("manifest");
    let package = directory.path().join("broken");
    write_package(
        &package,
        &VALID_APP_MANIFEST.replace("id = \"freya.conformance.temp-app\"", "id = \"Upper\""),
        "return {}\n",
    );
    let error = expect_error(
        validate_package_directory(&package),
        ConformanceErrorKind::Manifest,
        "malformed manifest",
    );
    assert!(
        error.message().contains("MANIFEST_INVALID"),
        "malformed manifest must preserve the stable code: {}",
        error.message()
    );

    let missing = directory.path().join("missing");
    expect_ok(
        fs::create_dir_all(missing.join("host")),
        "create missing package",
    );
    expect_ok(
        fs::write(missing.join("host").join("init.lua"), "return {}\n"),
        "write missing package entry",
    );
    let error = expect_error(
        validate_package_directory(&missing),
        ConformanceErrorKind::Layout,
        "missing manifest",
    );
    assert!(
        error.message().contains("app.toml"),
        "missing manifest diagnostic must name app.toml: {}",
        error.message()
    );

    let directory_manifest = directory.path().join("directory-manifest");
    expect_ok(
        fs::create_dir_all(directory_manifest.join(PACKAGE_MANIFEST_FILE)),
        "create directory manifest",
    );
    expect_error(
        validate_package_directory(&directory_manifest),
        ConformanceErrorKind::Layout,
        "manifest directory instead of file",
    );
}

#[test]
fn entry_path_escapes_and_missing_entries_are_rejected() {
    let directory = TestDirectory::new("entry");
    let escaping = directory.path().join("escaping");
    write_package(
        &escaping,
        &VALID_APP_MANIFEST.replace("\"host/init.lua\"", "\"../escape.lua\""),
        "return {}\n",
    );
    let error = expect_error(
        validate_package_directory(&escaping),
        ConformanceErrorKind::EntryConfinement,
        "escaping manifest entry",
    );
    assert!(
        error.message().contains("MANIFEST_PATH_ESCAPE"),
        "escape must preserve the stable code: {}",
        error.message()
    );

    let missing_entry = directory.path().join("missing-entry");
    expect_ok(fs::create_dir_all(&missing_entry), "create package root");
    expect_ok(
        fs::write(
            missing_entry.join(PACKAGE_MANIFEST_FILE),
            VALID_APP_MANIFEST,
        ),
        "write manifest with missing entry",
    );
    let error = expect_error(
        validate_package_directory(&missing_entry),
        ConformanceErrorKind::EntryConfinement,
        "missing entry file",
    );
    assert!(
        error.message().contains("MANIFEST_INVALID"),
        "missing entry must preserve the stable code: {}",
        error.message()
    );

    let non_lua = directory.path().join("non-lua");
    write_package(
        &non_lua,
        &VALID_APP_MANIFEST.replace("\"host/init.lua\"", "\"host/init.txt\""),
        "return {}\n",
    );
    expect_ok(
        fs::rename(
            non_lua.join("host").join("init.lua"),
            non_lua.join("host").join("init.txt"),
        ),
        "rename entry to non-Lua source",
    );
    let error = expect_error(
        validate_package_directory(&non_lua),
        ConformanceErrorKind::Layout,
        "non-Lua entry file",
    );
    assert!(
        error.message().contains(".lua"),
        "non-Lua entry diagnostic: {}",
        error.message()
    );
}

#[cfg(unix)]
#[test]
fn symlink_entry_escapes_and_package_symlinks_are_rejected() {
    use std::os::unix::fs::symlink;

    let directory = TestDirectory::new("symlink");
    let outside = directory.path().join("outside");
    expect_ok(fs::create_dir_all(&outside), "create outside directory");
    expect_ok(
        fs::write(outside.join("init.lua"), "return 'outside'\n"),
        "write outside entry",
    );

    let escaping = directory.path().join("escaping-entry");
    write_package(&escaping, VALID_APP_MANIFEST, "return {}\n");
    expect_ok(
        fs::remove_file(escaping.join("host").join("init.lua")),
        "remove real entry",
    );
    expect_ok(
        symlink(
            outside.join("init.lua"),
            escaping.join("host").join("init.lua"),
        ),
        "symlink escaping entry",
    );
    let error = expect_error(
        validate_package_directory(&escaping),
        ConformanceErrorKind::EntryConfinement,
        "symlink entry escape",
    );
    assert!(
        error.message().contains("MANIFEST_PATH_ESCAPE"),
        "symlink escape must preserve the stable code: {}",
        error.message()
    );

    let internal = directory.path().join("internal-symlink");
    write_package(&internal, VALID_APP_MANIFEST, "return {}\n");
    expect_ok(
        symlink(
            internal.join("host").join("init.lua"),
            internal.join("host").join("alias.lua"),
        ),
        "internal module symlink",
    );
    expect_error(
        validate_package_directory(&internal),
        ConformanceErrorKind::Layout,
        "internal symlink source",
    );

    let root = directory.path().join("package-root");
    expect_ok(fs::create_dir_all(&root), "create package root");
    expect_ok(
        symlink(&outside, root.join("linked-package")),
        "symlink package directory",
    );
    expect_error(
        scan_package_root(&root),
        ConformanceErrorKind::Layout,
        "symlink package directory in root",
    );
}

#[test]
fn duplicate_package_ids_are_rejected_within_and_across_roots() {
    let directory = TestDirectory::new("duplicate");
    let root = directory.path().join("root");
    write_package(&root.join("one"), VALID_APP_MANIFEST, "return {}\n");
    write_package(&root.join("two"), VALID_APP_MANIFEST, "return {}\n");
    let error = expect_error(
        scan_package_root(&root),
        ConformanceErrorKind::DuplicatePackageId,
        "duplicate ids in one root",
    );
    assert!(
        error.message().contains("freya.conformance.temp-app"),
        "duplicate diagnostic must name the id: {}",
        error.message()
    );

    let repository = directory.path().join("repository");
    write_repository_readmes(&repository);
    write_package(
        &repository.join("bundles").join("one"),
        VALID_APP_MANIFEST,
        "return {}\n",
    );
    write_package(
        &repository.join("plugins").join("two"),
        VALID_APP_MANIFEST,
        "return {}\n",
    );
    let error = expect_error(
        scan_repository_package_roots(&repository),
        ConformanceErrorKind::DuplicatePackageId,
        "duplicate ids across repository roots",
    );
    assert!(error.message().contains("freya.conformance.temp-app"));
}

#[test]
fn empty_package_root_scans_are_rejected() {
    let directory = TestDirectory::new("empty");
    let empty = directory.path().join("empty");
    expect_ok(fs::create_dir_all(&empty), "create empty package root");
    let error = expect_error(
        scan_package_root(&empty),
        ConformanceErrorKind::EmptyScan,
        "empty package root",
    );
    assert!(
        error.message().contains("no package directories"),
        "empty-scan diagnostic: {}",
        error.message()
    );

    expect_ok(
        fs::write(
            empty.join(PACKAGE_ROOT_README),
            "# Only documentation\n\nNo packages yet.\n",
        ),
        "write README only",
    );
    expect_error(
        scan_package_root(&empty),
        ConformanceErrorKind::EmptyScan,
        "README-only package root",
    );
}

#[test]
fn oversized_package_root_readme_is_rejected_by_the_oracle() {
    let directory = TestDirectory::new("oversized-readme");
    let root = directory.path().join("root");
    write_package(&root.join("package"), VALID_APP_MANIFEST, "return {}\n");
    expect_ok(
        fs::write(root.join(PACKAGE_ROOT_README), vec![b'x'; 1024 * 1024 + 1]),
        "write oversized README",
    );
    let error = expect_error(
        scan_package_root(&root),
        ConformanceErrorKind::Layout,
        "oversized package root README",
    );
    assert!(
        error.message().contains("exceeds"),
        "oversized README diagnostic: {}",
        error.message()
    );
}

#[test]
fn stray_root_files_and_missing_readmes_are_rejected() {
    let directory = TestDirectory::new("layout");
    let root = directory.path().join("root");
    write_package(&root.join("package"), VALID_APP_MANIFEST, "return {}\n");
    expect_ok(
        fs::write(root.join("notes.txt"), "stray file\n"),
        "write stray root file",
    );
    let error = expect_error(
        scan_package_root(&root),
        ConformanceErrorKind::Layout,
        "stray package root file",
    );
    assert!(
        error.message().contains("notes.txt"),
        "stray file diagnostic: {}",
        error.message()
    );

    let repository = directory.path().join("repository");
    write_repository_readmes(&repository);
    expect_ok(
        fs::remove_file(repository.join("plugins").join(PACKAGE_ROOT_README)),
        "remove plugins README",
    );
    let error = expect_error(
        scan_repository_package_roots(&repository),
        ConformanceErrorKind::Layout,
        "missing repository root README",
    );
    assert!(
        error.message().contains("README.md"),
        "missing README diagnostic: {}",
        error.message()
    );
}

#[cfg(unix)]
#[test]
fn repository_package_roots_cannot_escape_the_repository() {
    use std::os::unix::fs::symlink;

    let directory = TestDirectory::new("root-escape");
    let repository = directory.path().join("repository");
    write_repository_readmes(&repository);
    let outside = directory.path().join("outside");
    expect_ok(fs::create_dir_all(&outside), "create outside root");
    expect_ok(
        fs::write(outside.join(PACKAGE_ROOT_README), "# Outside\n"),
        "write outside README",
    );
    expect_ok(
        fs::remove_dir_all(repository.join("skills")),
        "remove skills root",
    );
    expect_ok(
        symlink(&outside, repository.join("skills")),
        "symlink escaping package root",
    );
    expect_error(
        scan_repository_package_roots(&repository),
        ConformanceErrorKind::PackageRoot,
        "repository root escape",
    );
}

#[test]
fn lua_sources_are_syntax_checked_without_executing_package_code() {
    let directory = TestDirectory::new("lua");
    let package = directory.path().join("valid-syntax");
    write_package(
        &package,
        VALID_APP_MANIFEST,
        "while true do end\nerror('package code must not execute during conformance')\n",
    );
    let conforming = expect_ok(
        validate_package_directory(&package),
        "valid syntax must compile without executing package code",
    );
    assert_eq!(conforming.lua_sources().len(), 1);

    let broken_module = directory.path().join("broken-module");
    write_package(&broken_module, VALID_APP_MANIFEST, "return {}\n");
    expect_ok(
        fs::create_dir_all(broken_module.join("host").join("lib")),
        "create module directory",
    );
    expect_ok(
        fs::write(
            broken_module.join("host").join("lib").join("broken.lua"),
            "local function broken(\n",
        ),
        "write broken module",
    );
    let error = expect_error(
        validate_package_directory(&broken_module),
        ConformanceErrorKind::LuaSource,
        "broken package-local module",
    );
    assert!(
        error.message().contains("broken.lua"),
        "Lua source diagnostic must name the file: {}",
        error.message()
    );

    let bytecode = directory.path().join("bytecode");
    write_package(&bytecode, VALID_APP_MANIFEST, "\u{1b}LuaS\u{0}\n");
    expect_error(
        validate_package_directory(&bytecode),
        ConformanceErrorKind::LuaSource,
        "bytecode entry source",
    );
}

#[test]
fn repository_roots_accept_conforming_packages_of_every_role() {
    let directory = TestDirectory::new("repository-ok");
    let repository = directory.path().join("repository");
    write_repository_readmes(&repository);
    write_package(
        &repository.join("bundles").join("sample-app"),
        VALID_APP_MANIFEST,
        "return {}\n",
    );
    write_package(
        &repository.join("skills").join("sample-skill"),
        VALID_SKILL_MANIFEST,
        "return {}\n",
    );
    write_package(
        &repository.join("plugins").join("sample-plugin"),
        VALID_PLUGIN_MANIFEST,
        "return {}\n",
    );
    let report = expect_ok(
        scan_repository_package_roots(&repository),
        "conforming repository packages",
    );
    assert_eq!(report.packages().len(), 3);
    let kinds: Vec<PackageKind> = report
        .packages()
        .iter()
        .map(|package| package.kind())
        .collect();
    assert_eq!(
        kinds,
        [PackageKind::App, PackageKind::Plugin, PackageKind::Skill]
    );
}

#[test]
fn conformance_validation_rejects_hidden_entries_and_shared_tree_bounds() {
    let directory = TestDirectory::new("bounds");

    let hidden_file = directory.path().join("hidden-file");
    write_package(&hidden_file, VALID_APP_MANIFEST, "return {}\n");
    expect_ok(
        fs::write(hidden_file.join(".secret"), "hidden"),
        "write hidden file",
    );
    let error = expect_error(
        validate_package_directory(&hidden_file),
        ConformanceErrorKind::Layout,
        "hidden package file",
    );
    assert!(error.message().contains("hidden"), "{}", error.message());

    let hidden_directory = directory.path().join("hidden-directory");
    write_package(&hidden_directory, VALID_APP_MANIFEST, "return {}\n");
    expect_ok(
        fs::create_dir_all(hidden_directory.join("host").join(".hidden")),
        "create hidden directory",
    );
    let error = expect_error(
        validate_package_directory(&hidden_directory),
        ConformanceErrorKind::Layout,
        "hidden package directory",
    );
    assert!(error.message().contains("hidden"), "{}", error.message());

    let file_count = directory.path().join("file-count");
    write_package(&file_count, VALID_APP_MANIFEST, "");
    for index in 0..(PackageInstallLimits::DEFAULT_MAX_FILES - 1) {
        expect_ok(
            fs::write(
                file_count.join("host").join(format!("mod{index:03}.lua")),
                "",
            ),
            "write count module",
        );
    }
    let error = expect_error(
        validate_package_directory(&file_count),
        ConformanceErrorKind::Layout,
        "too many files",
    );
    assert!(error.message().contains("maximum of"), "{error}");

    let depth = directory.path().join("depth");
    write_package(&depth, VALID_APP_MANIFEST, "return {}\n");
    let mut nested = depth.join("host");
    for index in 0..PackageInstallLimits::DEFAULT_MAX_DEPTH {
        nested = nested.join(format!("d{index:02}"));
        expect_ok(fs::create_dir_all(&nested), "create nested directory");
    }
    let error = expect_error(
        validate_package_directory(&depth),
        ConformanceErrorKind::Layout,
        "too deep",
    );
    assert!(error.message().contains("maximum depth of"), "{error}");

    let total_bytes = directory.path().join("total-bytes");
    write_package(&total_bytes, VALID_APP_MANIFEST, "return {}\n");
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
            fs::write(total_bytes.join("host").join(name), &large_source),
            "write large Lua source",
        );
    }
    let error = expect_error(
        validate_package_directory(&total_bytes),
        ConformanceErrorKind::Layout,
        "too many bytes",
    );
    assert!(error.message().contains("byte total limit"), "{error}");

    // A package at the structural boundaries still conforms.
    let boundary = directory.path().join("boundary");
    write_package(&boundary, VALID_APP_MANIFEST, "return {}\n");
    let mut nested = boundary.join("host");
    for index in 1..PackageInstallLimits::DEFAULT_MAX_DEPTH {
        nested = nested.join(format!("d{index:02}"));
        expect_ok(
            fs::create_dir_all(&nested),
            "create boundary depth directory",
        );
    }
    let extra_directories =
        PackageInstallLimits::DEFAULT_MAX_DIRECTORIES - PackageInstallLimits::DEFAULT_MAX_DEPTH;
    for index in 0..extra_directories {
        expect_ok(
            fs::create_dir_all(boundary.join("host").join(format!("extra{index:02}"))),
            "create boundary sibling directory",
        );
    }
    let extra_files = PackageInstallLimits::DEFAULT_MAX_FILES - 2;
    for index in 0..extra_files {
        expect_ok(
            fs::write(boundary.join("host").join(format!("mod{index:03}.lua")), ""),
            "write boundary module",
        );
    }
    let conforming = expect_ok(
        validate_package_directory(&boundary),
        "boundary package conforms",
    );
    assert_eq!(conforming.lua_sources().len(), 255);
}
