//! Storage key grammar, confined namespace path resolution and bounded scans.
//!
//! Storage keys are relative POSIX-style paths confined to one namespace
//! directory. Absolute paths, drive prefixes, backslashes, `.` or `..`
//! segments and symlink components are rejected fail-closed as path escapes or
//! invalid keys; every existing path component is inspected with
//! `symlink_metadata` before it is followed, so a link planted inside a
//! namespace cannot escape to the root, another app or another instance.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use super::error::{StorageError, StorageErrorCode};
use super::limits::StorageLimits;
use super::record::decode_record;

/// Maximum number of `/`-separated segments in one storage key.
pub(crate) const MAX_KEY_SEGMENTS: usize = 16;

/// Maximum UTF-8 byte length of one storage key segment.
pub(crate) const MAX_KEY_SEGMENT_BYTES: usize = 64;

/// One validated key and its stored value byte length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredEntry {
    pub(crate) key: String,
    pub(crate) value_bytes: usize,
}

/// The inspected state of one filesystem path component without following
/// symbolic links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PathState {
    Missing,
    Dir,
    File,
    Other,
}

/// Validates one storage key against the closed relative path grammar.
///
/// The key must be 1 to `max_key_bytes` UTF-8 bytes, carry 1 to
/// [`MAX_KEY_SEGMENTS`] `/`-separated segments of 1 to
/// [`MAX_KEY_SEGMENT_BYTES`] ASCII bytes using only letters, digits, `_`, `-`
/// and non-edge `.`, and must not name a Windows reserved device.
///
/// # Errors
///
/// Returns [`StorageErrorCode::PathEscape`] for absolute paths, drive
/// prefixes, backslashes and `.` or `..` segments, and
/// [`StorageErrorCode::InvalidKey`] for any other malformed key.
pub(crate) fn validate_key(key: &str, max_key_bytes: usize) -> Result<Vec<&str>, StorageError> {
    if key.is_empty() {
        return Err(invalid_key("the storage key must not be empty"));
    }
    if key.len() > max_key_bytes {
        return Err(invalid_key(format!(
            "the storage key must be at most {max_key_bytes} UTF-8 bytes"
        )));
    }
    if key.starts_with('/') || key.starts_with('\\') {
        return Err(path_escape(
            "the storage key must be relative to its namespace",
        ));
    }
    let bytes = key.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(path_escape("the storage key must not carry a drive prefix"));
    }
    if key.contains('\\') {
        return Err(path_escape("the storage key must use `/` separators only"));
    }
    if key.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(invalid_key(
            "the storage key must not contain control characters",
        ));
    }
    if key.ends_with('/') {
        return Err(invalid_key("the storage key must not end with a separator"));
    }
    let segments: Vec<&str> = key.split('/').collect();
    if segments.len() > MAX_KEY_SEGMENTS {
        return Err(invalid_key(format!(
            "the storage key must have at most {MAX_KEY_SEGMENTS} path segments"
        )));
    }
    for segment in &segments {
        validate_key_segment(segment)?;
    }
    Ok(segments)
}

/// Validates a key prefix used for bounded listing.
///
/// A prefix follows the key grammar, except that one trailing `/` is allowed
/// to name a directory prefix such as `notes/`. Prefixes are literal string
/// prefixes of stored keys; an empty prefix is invalid and callers use `None`
/// to list everything.
///
/// # Errors
///
/// Returns the same escape and invalid-key failures as [`validate_key`].
pub(crate) fn validate_prefix(prefix: &str, max_key_bytes: usize) -> Result<(), StorageError> {
    if prefix.is_empty() {
        return Err(invalid_key(
            "a storage list prefix must not be empty; use no prefix to list all keys",
        ));
    }
    if prefix.len() > max_key_bytes {
        return Err(invalid_key(format!(
            "the storage list prefix must be at most {max_key_bytes} UTF-8 bytes"
        )));
    }
    if prefix.starts_with('/') || prefix.starts_with('\\') {
        return Err(path_escape(
            "the storage list prefix must be relative to its namespace",
        ));
    }
    let bytes = prefix.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(path_escape(
            "the storage list prefix must not carry a drive prefix",
        ));
    }
    if prefix.contains('\\') {
        return Err(path_escape(
            "the storage list prefix must use `/` separators only",
        ));
    }
    if prefix.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(invalid_key(
            "the storage list prefix must not contain control characters",
        ));
    }
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    if trimmed.is_empty() {
        return Err(invalid_key("the storage list prefix must name a path"));
    }
    let _segments = validate_key(trimmed, max_key_bytes)?;
    Ok(())
}

fn validate_key_segment(segment: &str) -> Result<(), StorageError> {
    if segment.is_empty() {
        return Err(invalid_key(
            "the storage key must not contain empty path segments",
        ));
    }
    if segment == "." || segment == ".." {
        return Err(path_escape(
            "the storage key must not contain `.` or `..` path segments",
        ));
    }
    if segment.len() > MAX_KEY_SEGMENT_BYTES {
        return Err(invalid_key(format!(
            "one storage key segment must be at most {MAX_KEY_SEGMENT_BYTES} UTF-8 bytes"
        )));
    }
    if segment.starts_with('.') || segment.ends_with('.') {
        return Err(invalid_key(
            "a storage key segment must not start or end with `.`",
        ));
    }
    if !segment
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(invalid_key(
            "a storage key segment must contain only ASCII letters, digits, `_`, `-` or `.`",
        ));
    }
    if is_windows_reserved(segment) {
        return Err(invalid_key(
            "a storage key segment must not name a reserved device",
        ));
    }
    Ok(())
}

fn is_windows_reserved(segment: &str) -> bool {
    let base = segment
        .split('.')
        .next()
        .map_or_else(String::new, |part| part.to_ascii_uppercase());
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = base.as_bytes();
    bytes.len() == 4
        && (bytes.starts_with(b"COM") || bytes.starts_with(b"LPT"))
        && (b'1'..=b'9').contains(&bytes[3])
}

/// Inspects one path component without following symbolic links.
///
/// # Errors
///
/// Returns [`StorageErrorCode::PathEscape`] when the path itself is a symbolic
/// link and [`StorageErrorCode::Unavailable`] when it cannot be inspected.
pub(crate) fn inspect_path(path: &Path) -> Result<PathState, StorageError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(path_escape(format!(
            "storage path `{}` is a symbolic link",
            path.display()
        ))),
        Ok(metadata) if metadata.is_dir() => Ok(PathState::Dir),
        Ok(metadata) if metadata.is_file() => Ok(PathState::File),
        Ok(_) => Ok(PathState::Other),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(PathState::Missing),
        Err(error) => Err(unavailable(format!(
            "cannot inspect storage path `{}`: {error}",
            path.display()
        ))),
    }
}

/// Ensures one real directory child under a confined parent.
///
/// # Errors
///
/// Returns [`StorageErrorCode::PathEscape`] when the child is a symbolic link
/// and [`StorageErrorCode::Unavailable`] when it is not a directory or cannot
/// be created or inspected.
pub(crate) fn ensure_dir_child(
    parent: &Path,
    segment: &str,
    context: &str,
) -> Result<PathBuf, StorageError> {
    let candidate = parent.join(segment);
    match inspect_path(&candidate)? {
        PathState::Dir => Ok(candidate),
        PathState::Missing => {
            create_confined_dir(&candidate)?;
            Ok(candidate)
        }
        PathState::File | PathState::Other => Err(unavailable(format!(
            "{context} component `{}` is not a directory",
            candidate.display()
        ))),
    }
}

/// Walks a confined chain of directory segments, optionally creating missing
/// children.
///
/// Returns `Ok(None)` when `create` is false and a component is missing.
///
/// # Errors
///
/// Returns [`StorageErrorCode::PathEscape`] on a symbolic link component,
/// [`StorageErrorCode::Unavailable`] when a component is not a directory or
/// cannot be created or inspected.
pub(crate) fn confined_dir_chain(
    root: &Path,
    segments: &[&str],
    create: bool,
    context: &str,
) -> Result<Option<PathBuf>, StorageError> {
    let mut current = root.to_path_buf();
    for segment in segments {
        let candidate = current.join(segment);
        match inspect_path(&candidate)? {
            PathState::Dir => current = candidate,
            PathState::Missing => {
                if !create {
                    return Ok(None);
                }
                create_confined_dir(&candidate)?;
                current = candidate;
            }
            PathState::File | PathState::Other => {
                return Err(unavailable(format!(
                    "{context} component `{}` is not a directory",
                    candidate.display()
                )));
            }
        }
    }
    Ok(Some(current))
}

fn create_confined_dir(path: &Path) -> Result<(), StorageError> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => match inspect_path(path)? {
            PathState::Dir => Ok(()),
            PathState::Missing => Err(unavailable(format!(
                "storage directory `{}` disappeared while it was being created",
                path.display()
            ))),
            PathState::File | PathState::Other => Err(unavailable(format!(
                "storage directory `{}` is not a directory",
                path.display()
            ))),
        },
        Err(error) => Err(unavailable(format!(
            "cannot create storage directory `{}`: {error}",
            path.display()
        ))),
    }
}

/// Resolves an existing key path without creating directories.
///
/// Returns `Ok(None)` when the key or one of its parent directories does not
/// exist, and `Ok(Some(path))` when the exact key names a regular file.
///
/// # Errors
///
/// Returns [`StorageErrorCode::PathEscape`] on a symbolic link component,
/// [`StorageErrorCode::KeyConflict`] when a key component conflicts with a
/// directory or another file, and [`StorageErrorCode::InvalidData`] for
/// unsupported filesystem entry types.
pub(crate) fn resolve_existing_key(
    namespace_dir: &Path,
    segments: &[&str],
) -> Result<Option<PathBuf>, StorageError> {
    let Some((last, parents)) = segments.split_last() else {
        return Err(invalid_key("the storage key must not be empty"));
    };
    let mut current = namespace_dir.to_path_buf();
    for segment in parents {
        let candidate = current.join(segment);
        match inspect_path(&candidate)? {
            PathState::Dir => current = candidate,
            PathState::Missing => return Ok(None),
            PathState::File => {
                return Err(key_conflict(format!(
                    "a storage key component conflicts with a file while resolving `{}`",
                    segments.join("/")
                )));
            }
            PathState::Other => {
                return Err(invalid_data(format!(
                    "storage key path `{}` names an unsupported filesystem entry",
                    candidate.display()
                )));
            }
        }
    }
    let target = current.join(last);
    match inspect_path(&target)? {
        PathState::Missing => Ok(None),
        PathState::File => Ok(Some(target)),
        PathState::Dir => Err(key_conflict(format!(
            "the storage key `{}` names a directory rather than a value",
            segments.join("/")
        ))),
        PathState::Other => Err(invalid_data(format!(
            "storage key path `{}` names an unsupported filesystem entry",
            target.display()
        ))),
    }
}

/// Prepares the target path for a write, creating confined parent directories.
///
/// # Errors
///
/// Returns [`StorageErrorCode::PathEscape`] on a symbolic link component,
/// [`StorageErrorCode::KeyConflict`] when a parent component is a file or the
/// target is a directory, and [`StorageErrorCode::Unavailable`] when a
/// directory cannot be created or inspected.
pub(crate) fn prepare_write_target(
    namespace_dir: &Path,
    segments: &[&str],
) -> Result<PathBuf, StorageError> {
    let Some((last, parents)) = segments.split_last() else {
        return Err(invalid_key("the storage key must not be empty"));
    };
    let mut current = namespace_dir.to_path_buf();
    for segment in parents {
        let candidate = current.join(segment);
        match inspect_path(&candidate)? {
            PathState::Dir => current = candidate,
            PathState::Missing => {
                create_confined_dir(&candidate)?;
                current = candidate;
            }
            PathState::File => {
                return Err(key_conflict(format!(
                    "a storage key component conflicts with a file while resolving `{}`",
                    segments.join("/")
                )));
            }
            PathState::Other => {
                return Err(invalid_data(format!(
                    "storage key path `{}` names an unsupported filesystem entry",
                    candidate.display()
                )));
            }
        }
    }
    let target = current.join(last);
    match inspect_path(&target)? {
        PathState::Missing | PathState::File => Ok(target),
        PathState::Dir => Err(key_conflict(format!(
            "the storage key `{}` names a directory rather than a value",
            segments.join("/")
        ))),
        PathState::Other => Err(invalid_data(format!(
            "storage key path `{}` names an unsupported filesystem entry",
            target.display()
        ))),
    }
}

/// Scans and validates every stored entry in one namespace directory.
///
/// The scan is bounded by [`StorageLimits::max_keys`], validates every stored
/// key name and record, and rejects symbolic links and unsupported filesystem
/// entries fail-closed.
///
/// # Errors
///
/// Returns [`StorageErrorCode::PathEscape`] for a symbolic link,
/// [`StorageErrorCode::QuotaExceeded`] when stored keys exceed the key quota,
/// [`StorageErrorCode::InvalidData`] for malformed names or records, and
/// [`StorageErrorCode::Unavailable`] when the directory cannot be read.
pub(crate) fn scan_namespace(
    namespace_dir: &Path,
    limits: &StorageLimits,
) -> Result<Vec<StoredEntry>, StorageError> {
    let mut entries = Vec::new();
    let mut prefix = Vec::new();
    let mut budget = limits
        .max_keys()
        .saturating_mul(MAX_KEY_SEGMENTS.saturating_add(1));
    scan_dir(
        namespace_dir,
        &mut prefix,
        limits,
        &mut entries,
        &mut budget,
    )?;
    entries.sort_by(|left, right| left.key.cmp(&right.key));
    Ok(entries)
}

fn scan_dir(
    directory: &Path,
    prefix: &mut Vec<String>,
    limits: &StorageLimits,
    entries: &mut Vec<StoredEntry>,
    budget: &mut usize,
) -> Result<(), StorageError> {
    let reader = fs::read_dir(directory).map_err(|error| {
        unavailable(format!(
            "cannot read storage namespace directory `{}`: {error}",
            directory.display()
        ))
    })?;
    for entry in reader {
        if *budget == 0 {
            return Err(StorageError::new(
                StorageErrorCode::QuotaExceeded,
                "the stored namespace exceeds the bounded entry scan limit",
            ));
        }
        *budget -= 1;
        let entry = entry.map_err(|error| {
            unavailable(format!(
                "cannot read a storage namespace entry in `{}`: {error}",
                directory.display()
            ))
        })?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            return Err(invalid_data(
                "a stored namespace entry name is not valid UTF-8",
            ));
        };
        let name = name.to_owned();
        validate_key_segment(&name).map_err(|error| {
            invalid_data(format!(
                "a stored namespace entry name is invalid: {}",
                error.message()
            ))
        })?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            unavailable(format!(
                "cannot inspect stored namespace entry `{}`: {error}",
                path.display()
            ))
        })?;
        if metadata.file_type().is_symlink() {
            return Err(path_escape(format!(
                "stored namespace entry `{}` is a symbolic link",
                path.display()
            )));
        }
        prefix.push(name);
        if metadata.is_dir() {
            if prefix.len() >= MAX_KEY_SEGMENTS {
                return Err(invalid_data(
                    "a stored namespace directory exceeds the maximum key depth",
                ));
            }
            scan_dir(&path, prefix, limits, entries, budget)?;
        } else if metadata.is_file() {
            let key = prefix.join("/");
            validate_key(&key, limits.max_key_bytes()).map_err(|error| {
                invalid_data(format!(
                    "a stored namespace key is invalid: {}",
                    error.message()
                ))
            })?;
            if entries.len() >= limits.max_keys() {
                return Err(StorageError::new(
                    StorageErrorCode::QuotaExceeded,
                    format!(
                        "the stored namespace exceeds the {} key limit",
                        limits.max_keys()
                    ),
                ));
            }
            let value = read_record_file(&path, &key, limits)?;
            entries.push(StoredEntry {
                key,
                value_bytes: value.len(),
            });
        } else {
            return Err(invalid_data(format!(
                "stored namespace entry `{}` is not a regular file or directory",
                path.display()
            )));
        }
        let _popped = prefix.pop();
    }
    Ok(())
}

/// Reads and decodes one persisted record with explicit byte bounds.
///
/// # Errors
///
/// Returns [`StorageErrorCode::InvalidData`] when the file is larger than the
/// configured record bound or fails record decoding, and
/// [`StorageErrorCode::Unavailable`] when the file cannot be read.
pub(crate) fn read_record_file(
    path: &Path,
    key: &str,
    limits: &StorageLimits,
) -> Result<Vec<u8>, StorageError> {
    let file = File::open(path).map_err(|error| {
        unavailable(format!(
            "cannot open stored value `{}`: {error}",
            path.display()
        ))
    })?;
    let max_record = limits.max_record_bytes();
    let metadata = file.metadata().map_err(|error| {
        unavailable(format!(
            "cannot inspect stored value `{}`: {error}",
            path.display()
        ))
    })?;
    let max_record_u64 = u64::try_from(max_record).unwrap_or(u64::MAX);
    if metadata.len() > max_record_u64 {
        return Err(invalid_data(format!(
            "stored value for key `{key}` exceeds the {max_record} byte record bound"
        )));
    }
    let mut bytes = Vec::new();
    let limit = max_record_u64.saturating_add(1);
    file.take(limit).read_to_end(&mut bytes).map_err(|error| {
        unavailable(format!(
            "cannot read stored value `{}`: {error}",
            path.display()
        ))
    })?;
    if bytes.len() > max_record {
        return Err(invalid_data(format!(
            "stored value for key `{key}` exceeds the {max_record} byte record bound"
        )));
    }
    decode_record(key, &bytes, limits)
}

fn invalid_key(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::InvalidKey, message)
}

fn path_escape(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::PathEscape, message)
}

fn key_conflict(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::KeyConflict, message)
}

fn invalid_data(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::InvalidData, message)
}

fn unavailable(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::Unavailable, message)
}
