//! Contract tests for the app-private storage capability adapter.
//!
//! These tests drive the public `freya-capabilities` storage API from outside
//! the crate. They assert persistence across reopen, ephemeral cleanup and
//! instance-stop lifecycle, cross-app/cross-instance/scope isolation, key and
//! path confinement, atomic writes, quota rejection, capability authority
//! revocation, malformed persisted data rejection and concurrent safety.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, JoinHandle};

use freya_capabilities::{
    FileStorageBackend, StorageAccess, StorageBackend, StorageError, StorageErrorCode,
    StorageLimits, StorageScope,
};

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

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

fn expect_code<T>(result: Result<T, StorageError>, code: StorageErrorCode, context: &str) {
    let error = expect_err(result, context);
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(
        !error.message().is_empty(),
        "{context}: empty error message"
    );
}

fn join<T>(handle: JoinHandle<T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(_) => panic!("storage worker thread panicked"),
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-storage-contract-{label}-{}-{counter}",
            std::process::id()
        ));
        expect_ok(fs::create_dir_all(&path), "create temporary storage root");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn open_backend(root: &Path, limits: StorageLimits) -> FileStorageBackend {
    expect_ok(
        FileStorageBackend::open(root, limits),
        "open file storage backend",
    )
}

fn issue(
    backend: &FileStorageBackend,
    app_id: &str,
    instance_id: &str,
    scope: StorageScope,
) -> StorageAccess {
    expect_ok(
        backend.issue_access(app_id, instance_id, scope),
        "issue storage access",
    )
}

#[test]
fn app_scope_persists_across_reopen_while_ephemeral_clears_and_is_isolated() {
    let root = TempRoot::new("persistence");
    let limits = StorageLimits::default();
    let backend = open_backend(root.path(), limits);
    let root_path = backend.root().to_path_buf();
    let app_id = "lua.storage.app";
    let first_instance = "freya.instance.1";
    let second_instance = "freya.instance.2";

    let first_app = issue(&backend, app_id, first_instance, StorageScope::App);
    let first_ephemeral = issue(&backend, app_id, first_instance, StorageScope::Instance);
    expect_ok(
        backend.write(&first_app, "settings/theme", b"dark"),
        "write app setting",
    );
    expect_ok(
        backend.write(&first_app, "notes", b"hello"),
        "write app note",
    );
    expect_ok(
        backend.write(&first_ephemeral, "settings/theme", b"ephemeral-theme"),
        "write instance setting",
    );
    expect_ok(
        backend.write(&first_ephemeral, "scratch", b"temporary"),
        "write instance scratch",
    );

    assert!(expect_ok(
        backend.read(&first_app, "scratch"),
        "app scope cannot read instance key",
    )
    .is_none());
    assert!(expect_ok(
        backend.read(&first_ephemeral, "notes"),
        "instance scope cannot read app key",
    )
    .is_none());
    assert_eq!(
        expect_ok(
            backend.read(&first_ephemeral, "settings/theme"),
            "instance keeps its own value",
        ),
        Some(b"ephemeral-theme".to_vec())
    );

    let second_app = issue(&backend, app_id, second_instance, StorageScope::App);
    let second_ephemeral = issue(&backend, app_id, second_instance, StorageScope::Instance);
    assert_eq!(
        expect_ok(
            backend.read(&second_app, "settings/theme"),
            "second instance reads app storage",
        ),
        Some(b"dark".to_vec())
    );
    assert!(expect_ok(
        backend.read(&second_ephemeral, "scratch"),
        "second instance ephemeral is isolated",
    )
    .is_none());

    let entries = expect_ok(backend.list(&first_app, None, 8), "list app storage");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].key(), "notes");
    assert_eq!(entries[0].value_bytes(), 5);
    assert_eq!(entries[1].key(), "settings/theme");
    assert_eq!(entries[1].value_bytes(), 4);
    let prefixed = expect_ok(
        backend.list(&first_app, Some("settings/"), 8),
        "prefix list",
    );
    assert_eq!(prefixed.len(), 1);
    assert_eq!(prefixed[0].key(), "settings/theme");
    assert!(expect_ok(
        backend.list(&first_app, Some("missing/"), 8),
        "missing prefix",
    )
    .is_empty());

    drop(backend);
    let reopened = open_backend(&root_path, limits);
    let new_app = issue(&reopened, app_id, second_instance, StorageScope::App);
    let new_ephemeral = issue(&reopened, app_id, first_instance, StorageScope::Instance);
    assert_eq!(
        expect_ok(
            reopened.read(&new_app, "settings/theme"),
            "persistent survives reopen",
        ),
        Some(b"dark".to_vec())
    );
    assert_eq!(
        expect_ok(reopened.read(&new_app, "notes"), "persistent note"),
        Some(b"hello".to_vec())
    );
    assert_eq!(
        expect_ok(
            reopened.list(&new_app, None, 8),
            "persistent list after reopen",
        )
        .len(),
        2
    );
    assert!(expect_ok(
        reopened.read(&new_ephemeral, "scratch"),
        "ephemeral cleared on reopen",
    )
    .is_none());
    assert!(reopened
        .exists(&new_ephemeral, "settings/theme")
        .is_ok_and(|exists| !exists));
}

#[test]
fn stopping_instance_revokes_access_clears_ephemeral_and_preserves_persistent() {
    let root = TempRoot::new("stop");
    let backend = open_backend(root.path(), StorageLimits::default());
    let app_id = "lua.storage.stop";
    let first_instance = "freya.instance.1";
    let second_instance = "freya.instance.2";
    let third_instance = "freya.instance.3";

    let first_app = issue(&backend, app_id, first_instance, StorageScope::App);
    let first_ephemeral = issue(&backend, app_id, first_instance, StorageScope::Instance);
    let second_app = issue(&backend, app_id, second_instance, StorageScope::App);
    let second_ephemeral = issue(&backend, app_id, second_instance, StorageScope::Instance);
    expect_ok(
        backend.write(&first_app, "shared", b"persistent"),
        "write persistent",
    );
    expect_ok(
        backend.write(&first_ephemeral, "scratch", b"first-ephemeral"),
        "write first ephemeral",
    );
    expect_ok(
        backend.write(&second_ephemeral, "scratch", b"second-ephemeral"),
        "write second ephemeral",
    );

    let revoked = expect_ok(
        backend.stop_instance(app_id, first_instance),
        "stop first instance",
    );
    assert_eq!(revoked, 2);
    assert_eq!(
        expect_ok(backend.stop_instance(app_id, first_instance), "repeat stop"),
        0
    );
    for result in [
        backend.read(&first_app, "shared").map(|_| ()),
        backend.read(&first_ephemeral, "scratch").map(|_| ()),
        backend.write(&first_app, "shared", b"write-after-stop"),
        backend.list(&first_app, None, 8).map(|_| ()),
    ] {
        expect_code(result, StorageErrorCode::Revoked, "stopped instance access");
    }
    expect_code(
        backend.issue_access(app_id, first_instance, StorageScope::App),
        StorageErrorCode::Revoked,
        "stopped identity cannot regain authority",
    );
    expect_code(
        backend.issue_access(app_id, first_instance, StorageScope::Instance),
        StorageErrorCode::Revoked,
        "stopped identity cannot regain ephemeral authority",
    );
    let first_ephemeral_dir = backend
        .root()
        .join("v1")
        .join("ephemeral")
        .join(app_id)
        .join(first_instance);
    assert!(
        !first_ephemeral_dir.exists(),
        "stopping an instance must remove its ephemeral namespace"
    );
    let second_ephemeral_dir = backend
        .root()
        .join("v1")
        .join("ephemeral")
        .join(app_id)
        .join(second_instance);
    assert!(
        second_ephemeral_dir.exists(),
        "stopping one instance must not clear another instance"
    );

    assert_eq!(
        expect_ok(
            backend.read(&second_app, "shared"),
            "other instance still reads persistent",
        ),
        Some(b"persistent".to_vec())
    );
    assert_eq!(
        expect_ok(
            backend.read(&second_ephemeral, "scratch"),
            "other instance keeps ephemeral",
        ),
        Some(b"second-ephemeral".to_vec())
    );

    let third_app = issue(&backend, app_id, third_instance, StorageScope::App);
    let third_ephemeral = issue(&backend, app_id, third_instance, StorageScope::Instance);
    assert_eq!(
        expect_ok(
            backend.read(&third_app, "shared"),
            "fresh instance authority reads persistent storage",
        ),
        Some(b"persistent".to_vec())
    );
    assert!(expect_ok(
        backend.read(&third_ephemeral, "scratch"),
        "fresh instance ephemeral is empty",
    )
    .is_none());
}

#[test]
fn revoking_one_access_rejects_it_and_allows_fresh_host_authority() {
    let root = TempRoot::new("revoke");
    let foreign_root = TempRoot::new("revoke-foreign");
    let backend = open_backend(root.path(), StorageLimits::default());
    let foreign = open_backend(foreign_root.path(), StorageLimits::default());
    let app_id = "lua.storage.revoke";
    let instance_id = "freya.instance.1";
    let first = issue(&backend, app_id, instance_id, StorageScope::App);
    let second = issue(&backend, app_id, instance_id, StorageScope::App);
    expect_ok(backend.write(&first, "key", b"value"), "write value");
    assert!(backend.revoke_access(&first));
    assert!(!backend.revoke_access(&first));
    expect_code(
        backend.read(&first, "key"),
        StorageErrorCode::Revoked,
        "revoked access",
    );
    assert_eq!(
        expect_ok(backend.read(&second, "key"), "sibling access remains valid",),
        Some(b"value".to_vec())
    );
    let foreign_access = issue(&foreign, app_id, instance_id, StorageScope::App);
    assert!(!backend.revoke_access(&foreign_access));
    let fresh = issue(&backend, app_id, instance_id, StorageScope::App);
    assert_eq!(
        expect_ok(backend.read(&fresh, "key"), "fresh access"),
        Some(b"value".to_vec())
    );
}

#[test]
fn cross_app_and_cross_instance_access_are_isolated() {
    let root = TempRoot::new("isolation");
    let backend = open_backend(root.path(), StorageLimits::default());
    let app_a_first = issue(
        &backend,
        "lua.storage.a",
        "freya.instance.1",
        StorageScope::App,
    );
    let app_a_second = issue(
        &backend,
        "lua.storage.a",
        "freya.instance.2",
        StorageScope::App,
    );
    let app_b = issue(
        &backend,
        "lua.storage.b",
        "freya.instance.1",
        StorageScope::App,
    );
    let ephemeral_a_first = issue(
        &backend,
        "lua.storage.a",
        "freya.instance.1",
        StorageScope::Instance,
    );
    let ephemeral_a_second = issue(
        &backend,
        "lua.storage.a",
        "freya.instance.2",
        StorageScope::Instance,
    );

    expect_ok(
        backend.write(&app_a_first, "shared", b"app-a"),
        "write app a",
    );
    expect_ok(backend.write(&app_b, "shared", b"app-b"), "write app b");
    assert_eq!(
        expect_ok(backend.read(&app_a_second, "shared"), "app a shared"),
        Some(b"app-a".to_vec())
    );
    assert_eq!(
        expect_ok(backend.read(&app_b, "shared"), "app b isolated"),
        Some(b"app-b".to_vec())
    );
    let app_b_entries = expect_ok(backend.list(&app_b, None, 8), "app b list");
    assert_eq!(app_b_entries.len(), 1);
    assert_eq!(app_b_entries[0].key(), "shared");
    assert_eq!(app_b_entries[0].value_bytes(), 5);

    expect_ok(
        backend.write(&ephemeral_a_first, "scratch", b"first"),
        "write first ephemeral",
    );
    expect_ok(
        backend.write(&ephemeral_a_second, "scratch", b"second"),
        "write second ephemeral",
    );
    assert_eq!(
        expect_ok(
            backend.read(&ephemeral_a_first, "scratch"),
            "first ephemeral isolated",
        ),
        Some(b"first".to_vec())
    );
    assert_eq!(
        expect_ok(
            backend.read(&ephemeral_a_second, "scratch"),
            "second ephemeral isolated",
        ),
        Some(b"second".to_vec())
    );
    assert!(expect_ok(
        backend.read(&ephemeral_a_first, "shared"),
        "app scope is a different namespace from instance scope",
    )
    .is_none());
    assert!(expect_ok(
        backend.read(&app_a_first, "scratch"),
        "app scope cannot read ephemeral key",
    )
    .is_none());
    assert!(expect_ok(
        backend.read(&app_b, "scratch"),
        "app b cannot read app a ephemeral key",
    )
    .is_none());
}

#[test]
fn quota_rejections_leave_prior_values_and_other_namespaces_untouched() {
    let root = TempRoot::new("quota");
    let limits = expect_ok(StorageLimits::new(10, 6, 32, 2, 2), "valid quota limits");
    let backend = open_backend(root.path(), limits);
    let app_a = issue(
        &backend,
        "lua.storage.a",
        "freya.instance.1",
        StorageScope::App,
    );
    let app_b = issue(
        &backend,
        "lua.storage.b",
        "freya.instance.1",
        StorageScope::App,
    );
    let ephemeral = issue(
        &backend,
        "lua.storage.a",
        "freya.instance.1",
        StorageScope::Instance,
    );

    expect_ok(backend.write(&app_a, "a", b"123456"), "write a");
    expect_ok(backend.write(&app_a, "b", b"1234"), "write b");
    expect_code(
        backend.write(&app_a, "c", b"1"),
        StorageErrorCode::QuotaExceeded,
        "key quota",
    );
    expect_code(
        backend.write(&app_a, "a", b"1234567"),
        StorageErrorCode::QuotaExceeded,
        "value quota",
    );
    assert_eq!(
        expect_ok(backend.read(&app_a, "a"), "a intact after value rejection"),
        Some(b"123456".to_vec())
    );
    expect_ok(backend.write(&app_a, "a", b"12345"), "shrink a");
    expect_ok(backend.write(&app_a, "b", b"12345"), "grow b to byte quota");
    expect_code(
        backend.write(&app_a, "a", b"123456"),
        StorageErrorCode::QuotaExceeded,
        "namespace byte quota",
    );
    assert_eq!(
        expect_ok(backend.read(&app_a, "a"), "a intact after quota rejection"),
        Some(b"12345".to_vec())
    );
    assert_eq!(
        expect_ok(backend.read(&app_a, "b"), "b intact after quota rejection"),
        Some(b"12345".to_vec())
    );

    expect_ok(backend.write(&app_b, "a", b"123456"), "other app quota");
    expect_ok(
        backend.write(&ephemeral, "a", b"123456"),
        "instance quota separate",
    );
    expect_ok(backend.write(&app_a, "b", b"1234"), "free bytes in a");
    expect_ok(
        backend.write(&app_a, "a", b"123456"),
        "refill a within quota",
    );

    assert!(expect_ok(backend.delete(&app_a, "a"), "delete a"));
    assert!(!expect_ok(backend.delete(&app_a, "a"), "delete missing"));
    expect_ok(backend.write(&app_a, "c", b"12345"), "write c within quota");
    assert_eq!(
        expect_ok(backend.read(&app_a, "c"), "c written"),
        Some(b"12345".to_vec())
    );

    expect_code(
        backend.list(&app_a, None, 0),
        StorageErrorCode::InvalidArgument,
        "zero list limit",
    );
    expect_code(
        backend.list(&app_a, None, 3),
        StorageErrorCode::InvalidArgument,
        "list limit above configured bound",
    );
    let entries = expect_ok(backend.list(&app_a, None, 1), "bounded list");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].key(), "b");
}

#[test]
fn failed_overwrites_keep_previous_values_and_clean_temporary_records() {
    let root = TempRoot::new("atomic");
    let limits = expect_ok(StorageLimits::new(64, 10, 32, 4, 4), "atomic test limits");
    let backend = open_backend(root.path(), limits);
    let access = issue(
        &backend,
        "lua.storage.atomic",
        "freya.instance.1",
        StorageScope::App,
    );
    expect_ok(backend.write(&access, "config", b"old-value"), "write old");
    expect_code(
        backend.write(&access, "config", b"too-large-value"),
        StorageErrorCode::QuotaExceeded,
        "failed overwrite",
    );
    assert_eq!(
        expect_ok(backend.read(&access, "config"), "old value intact"),
        Some(b"old-value".to_vec())
    );
    let temp_dir = backend.root().join("v1").join("tmp");
    let temp_entries: Vec<_> = expect_ok(fs::read_dir(&temp_dir), "read temp dir")
        .map(|entry| expect_ok(entry, "temp dir entry"))
        .collect();
    assert!(
        temp_entries.is_empty(),
        "failed write must clean its temp record"
    );

    expect_ok(backend.write(&access, "a", b"file"), "write file key a");
    expect_code(
        backend.write(&access, "a/b", b"nested"),
        StorageErrorCode::KeyConflict,
        "nested key conflicts with file component",
    );
    assert_eq!(
        expect_ok(backend.read(&access, "a"), "file key intact"),
        Some(b"file".to_vec())
    );
    assert!(expect_ok(backend.delete(&access, "a"), "delete a"));
    expect_ok(backend.write(&access, "a/b", b"nested"), "write nested");
    expect_code(
        backend.write(&access, "a", b"file"),
        StorageErrorCode::KeyConflict,
        "file key conflicts with directory",
    );
    assert_eq!(
        expect_ok(backend.read(&access, "a/b"), "nested key intact"),
        Some(b"nested".to_vec())
    );
    assert!(expect_ok(
        backend.delete(&access, "a/b"),
        "delete nested key"
    ));
    let nested_parent = backend
        .root()
        .join("v1")
        .join("persistent")
        .join("lua.storage.atomic")
        .join("a");
    assert!(
        !nested_parent.exists(),
        "deleting a nested key must prune its empty parent directories"
    );

    expect_ok(fs::remove_dir_all(&temp_dir), "remove temp dir");
    expect_ok(fs::write(&temp_dir, b"blocked"), "block temp dir path");
    expect_code(
        backend.write(&access, "config", b"new-value"),
        StorageErrorCode::Unavailable,
        "unusable temp directory fails closed",
    );
    assert_eq!(
        expect_ok(
            backend.read(&access, "config"),
            "old value after io failure"
        ),
        Some(b"old-value".to_vec())
    );
}

#[test]
fn concurrent_writes_and_quota_accounting_are_safe() {
    let root = TempRoot::new("concurrent");
    let backend: Arc<dyn StorageBackend> = Arc::new(open_backend(
        root.path(),
        expect_ok(StorageLimits::new(100, 8, 32, 16, 16), "concurrent limits"),
    ));
    let access = issue_through(
        backend.as_ref(),
        "lua.storage.concurrent",
        "freya.instance.1",
    );
    let writers = 8;
    let barrier = Arc::new(Barrier::new(writers));
    let mut handles = Vec::new();
    for index in 0..writers {
        let backend = Arc::clone(&backend);
        let access = access.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let key = format!("key-{index}");
            let value = [b'v'; 8];
            let _arrived = barrier.wait();
            backend.write(&access, &key, &value)
        }));
    }
    for handle in handles {
        expect_ok(join(handle), "concurrent unique write");
    }
    let entries = expect_ok(backend.list(&access, None, 16), "list concurrent keys");
    assert_eq!(entries.len(), writers);
    for index in 0..writers {
        let key = format!("key-{index}");
        assert_eq!(
            expect_ok(backend.read(&access, &key), "read concurrent key"),
            Some(vec![b'v'; 8])
        );
    }

    let same_root = TempRoot::new("concurrent-same-key");
    let same_key_backend: Arc<dyn StorageBackend> =
        Arc::new(open_backend(same_root.path(), StorageLimits::default()));
    let same_access = issue_through(
        same_key_backend.as_ref(),
        "lua.storage.concurrent",
        "freya.instance.1",
    );
    let writers = 8;
    let barrier = Arc::new(Barrier::new(writers));
    let mut handles = Vec::new();
    for index in 0..writers {
        let backend = Arc::clone(&same_key_backend);
        let access = same_access.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let marker = u8::try_from(index).map_or(b'a', |offset| b'a'.saturating_add(offset));
            let value = vec![marker; 64];
            let _arrived = barrier.wait();
            backend.write(&access, "shared", &value)
        }));
    }
    for handle in handles {
        expect_ok(join(handle), "concurrent same-key write");
    }
    let value = expect_ok(
        same_key_backend.read(&same_access, "shared"),
        "read shared key",
    );
    assert_eq!(value.as_ref().map(Vec::len), Some(64));
    let entries = expect_ok(same_key_backend.list(&same_access, None, 8), "list shared");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].value_bytes(), 64);

    let quota_root = TempRoot::new("concurrent-quota");
    let quota_backend: Arc<dyn StorageBackend> = Arc::new(open_backend(
        quota_root.path(),
        expect_ok(
            StorageLimits::new(20, 4, 32, 5, 5),
            "concurrent quota limits",
        ),
    ));
    let quota_access = issue_through(
        quota_backend.as_ref(),
        "lua.storage.concurrent",
        "freya.instance.1",
    );
    let writers = 8;
    let barrier = Arc::new(Barrier::new(writers));
    let mut handles = Vec::new();
    for index in 0..writers {
        let backend = Arc::clone(&quota_backend);
        let access = quota_access.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let key = format!("q-{index}");
            let _arrived = barrier.wait();
            match backend.write(&access, &key, b"data") {
                Ok(()) => true,
                Err(error) if error.code() == StorageErrorCode::QuotaExceeded => false,
                Err(error) => panic!("unexpected concurrent quota error: {error}"),
            }
        }));
    }
    let mut accepted = 0usize;
    for handle in handles {
        if join(handle) {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 5);
    let entries = expect_ok(quota_backend.list(&quota_access, None, 5), "quota list");
    assert_eq!(entries.len(), 5);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.value_bytes())
            .sum::<usize>(),
        20
    );
}

fn issue_through(backend: &dyn StorageBackend, app_id: &str, instance_id: &str) -> StorageAccess {
    expect_ok(
        backend.issue_access(app_id, instance_id, StorageScope::App),
        "issue trait-object storage access",
    )
}

#[test]
fn open_rejects_unusable_roots_and_layout_tampering() {
    let root = TempRoot::new("open");
    expect_code(
        FileStorageBackend::open("", StorageLimits::default()),
        StorageErrorCode::InvalidConfig,
        "empty root",
    );
    let file_root = root.path().join("file-root");
    expect_ok(fs::write(&file_root, b"not a directory"), "write file root");
    expect_code(
        FileStorageBackend::open(&file_root, StorageLimits::default()),
        StorageErrorCode::InvalidConfig,
        "file root",
    );
    let tampered = TempRoot::new("tampered-layout");
    expect_ok(
        fs::write(tampered.path().join("v1"), b"not a directory"),
        "write layout file",
    );
    expect_code(
        FileStorageBackend::open(tampered.path(), StorageLimits::default()),
        StorageErrorCode::Unavailable,
        "layout component file",
    );
}
