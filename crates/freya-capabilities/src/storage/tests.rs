//! Unit tests for the storage adapter's private path, record and authority
//! boundaries.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::access::StorageAccess;
use super::error::StorageErrorCode;
use super::path::{validate_key, validate_prefix};
use super::record::{decode_record, encode_record};
use super::{FileStorageBackend, StorageBackend, StorageError, StorageLimits, StorageScope};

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

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-storage-unit-{label}-{}-{counter}",
            std::process::id()
        ));
        expect_ok(
            fs::create_dir_all(&path),
            "create temporary storage unit root",
        );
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

fn tiny_limits() -> StorageLimits {
    expect_ok(
        StorageLimits::new(64, 32, 32, 8, 4),
        "valid tiny storage limits",
    )
}

fn open_backend(root: &Path, limits: StorageLimits) -> FileStorageBackend {
    expect_ok(
        FileStorageBackend::open(root, limits),
        "open file storage backend",
    )
}

fn issue_app(backend: &FileStorageBackend, app_id: &str) -> StorageAccess {
    expect_ok(
        backend.issue_access(app_id, "freya.instance.1", StorageScope::App),
        "issue app storage access",
    )
}

fn namespace_dir(
    backend: &FileStorageBackend,
    app_id: &str,
    instance_id: &str,
    scope: StorageScope,
) -> PathBuf {
    match scope {
        StorageScope::App => backend.root().join("v1").join("persistent").join(app_id),
        StorageScope::Instance => backend
            .root()
            .join("v1")
            .join("ephemeral")
            .join(app_id)
            .join(instance_id),
    }
}

#[test]
fn error_codes_and_scopes_have_stable_spellings() {
    let codes = [
        (StorageErrorCode::InvalidConfig, "STORAGE_INVALID_CONFIG"),
        (
            StorageErrorCode::InvalidNamespace,
            "STORAGE_INVALID_NAMESPACE",
        ),
        (StorageErrorCode::InvalidKey, "STORAGE_INVALID_KEY"),
        (
            StorageErrorCode::InvalidArgument,
            "STORAGE_INVALID_ARGUMENT",
        ),
        (StorageErrorCode::PathEscape, "STORAGE_PATH_ESCAPE"),
        (StorageErrorCode::AccessDenied, "STORAGE_ACCESS_DENIED"),
        (StorageErrorCode::Revoked, "STORAGE_REVOKED"),
        (StorageErrorCode::KeyConflict, "STORAGE_KEY_CONFLICT"),
        (StorageErrorCode::QuotaExceeded, "STORAGE_QUOTA_EXCEEDED"),
        (StorageErrorCode::InvalidData, "STORAGE_INVALID_DATA"),
        (StorageErrorCode::Unavailable, "STORAGE_UNAVAILABLE"),
    ];
    for (code, spelling) in codes {
        assert_eq!(code.as_str(), spelling);
        assert_eq!(code.to_string(), spelling);
    }
    let error = StorageError::new(StorageErrorCode::InvalidKey, "bad key");
    assert_eq!(error.code(), StorageErrorCode::InvalidKey);
    assert_eq!(error.message(), "bad key");
    assert_eq!(error.to_string(), "[STORAGE_INVALID_KEY] bad key");
    let scopes = [
        (StorageScope::App, "app"),
        (StorageScope::Instance, "instance"),
    ];
    for (scope, spelling) in scopes {
        assert_eq!(scope.as_str(), spelling);
        assert_eq!(scope.to_string(), spelling);
    }
}

#[test]
fn limits_reject_zero_and_unrepresentable_bounds() {
    expect_code(
        StorageLimits::new(0, 1, 1, 1, 1),
        StorageErrorCode::InvalidConfig,
        "zero namespace bytes",
    );
    expect_code(
        StorageLimits::new(1, 0, 1, 1, 1),
        StorageErrorCode::InvalidConfig,
        "zero value bytes",
    );
    expect_code(
        StorageLimits::new(1, 1, 0, 1, 1),
        StorageErrorCode::InvalidConfig,
        "zero key bytes",
    );
    expect_code(
        StorageLimits::new(1, 1, 1, 0, 1),
        StorageErrorCode::InvalidConfig,
        "zero keys",
    );
    expect_code(
        StorageLimits::new(1, 1, 1, 1, 0),
        StorageErrorCode::InvalidConfig,
        "zero list entries",
    );
    expect_ok(
        StorageLimits::new(1, 1, 1, 1, 1),
        "small positive limits are enforceable",
    );
    expect_code(
        StorageLimits::new(usize::MAX, usize::MAX, usize::MAX, 1, 1),
        StorageErrorCode::InvalidConfig,
        "unrepresentable record length",
    );
}

#[test]
fn keys_accept_relative_paths_and_reject_escapes_and_malformed_shapes() {
    for valid in [
        "notes",
        "notes/today",
        "a/b/c",
        "user-1/profile.json",
        "Mixed/Case_2.txt",
        "a.b/c-d",
    ] {
        let segments = expect_ok(validate_key(valid, 256), valid);
        assert!(!segments.is_empty());
    }
    for escaped in [
        "/etc/passwd",
        "\\root",
        "../escape",
        "..",
        ".",
        "a/../b",
        "a/./b",
        "C:\\escape",
        "C:escape",
        "a:b",
        "a\\b",
    ] {
        expect_code(
            validate_key(escaped, 256),
            StorageErrorCode::PathEscape,
            escaped,
        );
    }
    let too_long_segment = "a".repeat(65);
    let too_many_segments = (0..17)
        .map(|index| format!("s{index}"))
        .collect::<Vec<_>>()
        .join("/");
    for invalid in [
        String::new(),
        "a//b".to_owned(),
        "a/".to_owned(),
        ".hidden".to_owned(),
        "trailing.".to_owned(),
        "has space".to_owned(),
        "tab\tkey".to_owned(),
        "CON".to_owned(),
        "com1.txt".to_owned(),
        too_long_segment,
        too_many_segments,
        "k".repeat(257),
    ] {
        expect_code(
            validate_key(&invalid, 256),
            StorageErrorCode::InvalidKey,
            &invalid,
        );
    }
    for valid_prefix in ["notes", "notes/", "a/b", "a/b/"] {
        expect_ok(validate_prefix(valid_prefix, 256), valid_prefix);
    }
    for escaped_prefix in ["/notes", "/", "../notes", "a/../b", "C:/notes"] {
        expect_code(
            validate_prefix(escaped_prefix, 256),
            StorageErrorCode::PathEscape,
            escaped_prefix,
        );
    }
    for invalid_prefix in ["", "notes//", ".hidden/"] {
        expect_code(
            validate_prefix(invalid_prefix, 256),
            StorageErrorCode::InvalidKey,
            invalid_prefix,
        );
    }
}

#[test]
fn record_round_trip_validates_magic_lengths_key_and_checksum() {
    let limits = tiny_limits();
    let key = "notes/today";
    let value = b"bounded value";
    let record = expect_ok(encode_record(key, value, &limits), "encode record");
    assert_eq!(
        expect_ok(decode_record(key, &record, &limits), "decode record"),
        value.to_vec()
    );

    let mut truncated = record.clone();
    let _popped = truncated.pop();
    expect_code(
        decode_record(key, &truncated, &limits),
        StorageErrorCode::InvalidData,
        "truncated record",
    );

    let mut trailing = record.clone();
    trailing.push(0);
    expect_code(
        decode_record(key, &trailing, &limits),
        StorageErrorCode::InvalidData,
        "trailing bytes",
    );

    let mut bad_magic = record.clone();
    bad_magic[0] ^= 0xFF;
    expect_code(
        decode_record(key, &bad_magic, &limits),
        StorageErrorCode::InvalidData,
        "bad magic",
    );

    let mut bad_checksum = record.clone();
    let last = bad_checksum.len() - 1;
    bad_checksum[last] ^= 0x01;
    expect_code(
        decode_record(key, &bad_checksum, &limits),
        StorageErrorCode::InvalidData,
        "corrupted payload byte",
    );

    expect_code(
        decode_record("notes/other", &record, &limits),
        StorageErrorCode::InvalidData,
        "record belongs to another key",
    );

    let mut bad_length = record.clone();
    bad_length[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    expect_code(
        decode_record(key, &bad_length, &limits),
        StorageErrorCode::InvalidData,
        "oversized value length",
    );

    expect_code(
        encode_record("", value, &limits),
        StorageErrorCode::InvalidKey,
        "empty key",
    );
    expect_code(
        encode_record(key, &[0u8; 33], &limits),
        StorageErrorCode::QuotaExceeded,
        "oversized value",
    );
}

#[test]
fn forged_foreign_and_mismatched_access_tokens_are_rejected() {
    let first_root = TempRoot::new("authority-first");
    let second_root = TempRoot::new("authority-second");
    let first = open_backend(first_root.path(), StorageLimits::default());
    let second = open_backend(second_root.path(), StorageLimits::default());
    let access = issue_app(&first, "lua.storage.app");
    expect_ok(
        first.write(&access, "note", b"original"),
        "write initial value",
    );

    let unknown_id = StorageAccess::new(
        access.backend_id(),
        9_999,
        access.app_id().to_owned(),
        access.instance_id().to_owned(),
        access.scope(),
    );
    expect_code(
        first.read(&unknown_id, "note"),
        StorageErrorCode::AccessDenied,
        "unknown access id",
    );

    let wrong_app = StorageAccess::new(
        access.backend_id(),
        access.access_id(),
        "lua.storage.other".to_owned(),
        access.instance_id().to_owned(),
        access.scope(),
    );
    expect_code(
        first.write(&wrong_app, "note", b"forged"),
        StorageErrorCode::AccessDenied,
        "mismatched app authority",
    );

    let wrong_scope = StorageAccess::new(
        access.backend_id(),
        access.access_id(),
        access.app_id().to_owned(),
        access.instance_id().to_owned(),
        StorageScope::Instance,
    );
    expect_code(
        first.read(&wrong_scope, "note"),
        StorageErrorCode::AccessDenied,
        "mismatched scope authority",
    );

    expect_code(
        second.read(&access, "note"),
        StorageErrorCode::AccessDenied,
        "foreign backend access",
    );
    expect_code(
        second.write(&access, "foreign", b"value"),
        StorageErrorCode::AccessDenied,
        "foreign backend write",
    );
    assert_eq!(
        expect_ok(first.read(&access, "note"), "original value intact"),
        Some(b"original".to_vec())
    );
}

#[test]
fn escape_attempts_are_rejected_before_touching_the_filesystem() {
    let root = TempRoot::new("escape");
    let backend = open_backend(root.path(), StorageLimits::default());
    let access = issue_app(&backend, "lua.storage.app");
    expect_code(
        backend.write(&access, "../outside", b"escape"),
        StorageErrorCode::PathEscape,
        "parent traversal key",
    );
    expect_code(
        backend.write(&access, "/absolute", b"escape"),
        StorageErrorCode::PathEscape,
        "absolute key",
    );
    assert!(
        !root.path().join("outside").exists(),
        "a rejected key must not create a file outside the namespace"
    );
    assert!(
        !root.path().join("v1").join("outside").exists(),
        "a rejected key must not create a file outside persistent storage"
    );
}

#[cfg(unix)]
#[test]
fn symlink_components_targets_and_namespaces_fail_closed() {
    use std::os::unix::fs::symlink;

    let root = TempRoot::new("symlink");
    let outside = TempRoot::new("symlink-outside");
    let outside_file = outside.path().join("secret.txt");
    expect_ok(fs::write(&outside_file, b"outside"), "write outside file");
    let outside_dir = outside.path().join("dir");
    expect_ok(fs::create_dir(&outside_dir), "create outside directory");
    expect_ok(
        fs::write(outside_dir.join("value"), b"outside-dir"),
        "write outside dir file",
    );

    let backend = open_backend(root.path(), StorageLimits::default());
    let access = issue_app(&backend, "lua.storage.app");
    let namespace = namespace_dir(
        &backend,
        "lua.storage.app",
        "freya.instance.1",
        StorageScope::App,
    );
    expect_ok(fs::write(namespace.join("seed"), b"seed"), "seed namespace");
    expect_ok(fs::remove_file(namespace.join("seed")), "remove seed");

    let target_link = namespace.join("link");
    expect_ok(symlink(&outside_file, &target_link), "target symlink");
    for result in [
        backend.read(&access, "link").map(|_| ()),
        backend.write(&access, "link", b"replace"),
        backend.exists(&access, "link").map(|_| ()),
        backend.delete(&access, "link").map(|_| ()),
    ] {
        expect_code(result, StorageErrorCode::PathEscape, "target symlink");
    }
    assert_eq!(
        expect_ok(fs::read(&outside_file), "outside file intact"),
        b"outside"
    );

    let dir_link = namespace.join("escape");
    expect_ok(symlink(&outside_dir, &dir_link), "directory symlink");
    expect_code(
        backend.write(&access, "escape/value", b"escape"),
        StorageErrorCode::PathEscape,
        "symlinked parent component",
    );
    expect_code(
        backend.read(&access, "escape/value"),
        StorageErrorCode::PathEscape,
        "symlinked read component",
    );
    expect_code(
        backend.list(&access, Some("escape"), 4),
        StorageErrorCode::PathEscape,
        "list rejects symlink entries",
    );
    expect_ok(fs::remove_file(&dir_link), "remove directory symlink");

    let other_namespace = backend
        .root()
        .join("v1")
        .join("persistent")
        .join("lua.storage.other");
    expect_ok(
        symlink(&namespace, &other_namespace),
        "foreign namespace symlink",
    );
    expect_code(
        backend.issue_access("lua.storage.other", "freya.instance.1", StorageScope::App),
        StorageErrorCode::PathEscape,
        "namespace directory symlink",
    );
}

#[test]
fn malformed_and_foreign_persisted_records_fail_closed() {
    let root = TempRoot::new("corrupt");
    let backend = open_backend(root.path(), StorageLimits::default());
    let access = issue_app(&backend, "lua.storage.app");
    expect_ok(
        backend.write(&access, "notes/today", b"complete value"),
        "write initial record",
    );
    let namespace = namespace_dir(
        &backend,
        "lua.storage.app",
        "freya.instance.1",
        StorageScope::App,
    );
    let record_path = namespace.join("notes").join("today");

    let mut corrupted = expect_ok(fs::read(&record_path), "read stored record");
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0xFF;
    expect_ok(fs::write(&record_path, &corrupted), "corrupt record");
    expect_code(
        backend.read(&access, "notes/today"),
        StorageErrorCode::InvalidData,
        "corrupted record read",
    );
    expect_code(
        backend.list(&access, None, 4),
        StorageErrorCode::InvalidData,
        "corrupted record list",
    );
    expect_code(
        backend.write(&access, "notes/other", b"value"),
        StorageErrorCode::InvalidData,
        "write refuses a corrupted namespace",
    );

    let moved_source = namespace.join("notes").join("today");
    let moved_target = namespace.join("notes").join("tomorrow");
    expect_ok(fs::rename(&moved_source, &moved_target), "move record");
    expect_code(
        backend.read(&access, "notes/tomorrow"),
        StorageErrorCode::InvalidData,
        "record stored for another key",
    );
    expect_ok(fs::remove_file(&moved_target), "remove moved record");

    let garbage = namespace.join("garbage");
    expect_ok(fs::write(&garbage, b"not a record"), "write garbage file");
    expect_code(
        backend.read(&access, "garbage"),
        StorageErrorCode::InvalidData,
        "garbage record",
    );
    expect_code(
        backend.list(&access, None, 4),
        StorageErrorCode::InvalidData,
        "garbage record list",
    );
    expect_ok(fs::remove_file(&garbage), "remove garbage record");

    let hidden = namespace.join(".hidden");
    expect_ok(fs::write(&hidden, b"hidden"), "write hidden file");
    expect_code(
        backend.list(&access, None, 4),
        StorageErrorCode::InvalidData,
        "invalid stored key name",
    );
    expect_ok(fs::remove_file(&hidden), "remove hidden file");

    expect_code(
        backend.issue_access("Bad App", "freya.instance.1", StorageScope::App),
        StorageErrorCode::InvalidNamespace,
        "invalid app id",
    );
    expect_code(
        backend.issue_access("lua.storage.app", "../instance", StorageScope::App),
        StorageErrorCode::InvalidNamespace,
        "invalid instance id",
    );
}
