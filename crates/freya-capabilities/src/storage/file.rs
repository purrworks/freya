//! File-backed app-private persistent and ephemeral storage adapter.
//!
//! [`FileStorageBackend`] owns one canonical root directory laid out as:
//!
//! ```text
//! <root>/v1/persistent/<app_id>/              app-persistent namespace
//! <root>/v1/ephemeral/<app_id>/<instance_id>/ instance-ephemeral namespace
//! <root>/v1/tmp/                              temporary atomic-write records
//! ```
//!
//! Opening the backend creates or verifies the root layout, clears the whole
//! ephemeral tree (so a process restart clears every dead instance ephemeral
//! namespace), clears temporary write records, probes root writability and
//! rejects a root that is not usable. Persistent namespaces remain across
//! reopen.
//!
//! Each stored key is one framed `storage/v1` record file with a bounded
//! header, key, opaque value and integrity checksum. Writes create a unique
//! temporary record under `<root>/v1/tmp`, `sync_all` it and rename it onto the
//! target path, so a failed validation, quota, write or rename leaves the
//! previous value intact. Every path component under the root is inspected
//! without following symbolic links before use, so a symlink planted in a
//! namespace cannot escape to the root, another app or another instance.
//!
//! All state and filesystem operations are serialized behind one synchronous
//! mutex: there is no lock held across an await, quota accounting is exact
//! under concurrent writes and revoked access cannot race an in-flight
//! operation. One active backend per root is expected, matching the other
//! file-backed runtime adapters; there is no cross-process lock.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use super::access::{validate_app_id, validate_instance_id, StorageAccess, StorageScope};
use super::backend::{StorageBackend, StorageEntry};
use super::error::{StorageError, StorageErrorCode};
use super::limits::StorageLimits;
use super::path::{
    confined_dir_chain, ensure_dir_child, inspect_path, prepare_write_target, read_record_file,
    resolve_existing_key, scan_namespace, validate_key, validate_prefix, PathState,
};
use super::record::encode_record;

const LAYOUT_DIR: &str = "v1";
const PERSISTENT_DIR: &str = "persistent";
const EPHEMERAL_DIR: &str = "ephemeral";
const TEMP_DIR: &str = "tmp";
const TEMP_FILE_ATTEMPTS: usize = 8;

static NEXT_BACKEND_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(1);

/// File-backed storage adapter for app-private persistent and ephemeral
/// namespaces.
///
/// The adapter implements [`StorageBackend`]. It stores opaque bytes only and
/// carries no Lua, provider, frontend, kernel or runtime type. Host
/// composition opens it with an explicit root and [`StorageLimits`], issues
/// access only through [`StorageBackend::issue_access`] after host capability
/// authorization and calls [`StorageBackend::stop_instance`] when an app
/// instance stops.
#[derive(Debug)]
pub struct FileStorageBackend {
    root: PathBuf,
    persistent_root: PathBuf,
    ephemeral_root: PathBuf,
    temp_root: PathBuf,
    limits: StorageLimits,
    backend_id: u64,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    next_access: u64,
    accesses: BTreeMap<u64, AccessState>,
    stopped_instances: BTreeSet<(String, String)>,
}

impl Inner {
    fn new() -> Self {
        Self {
            next_access: 0,
            accesses: BTreeMap::new(),
            stopped_instances: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct AccessRecord {
    app_id: String,
    instance_id: String,
    scope: StorageScope,
}

#[derive(Clone, Debug)]
enum AccessState {
    Active(AccessRecord),
    Revoked(AccessRecord),
}

impl FileStorageBackend {
    /// Opens or creates a file-backed storage adapter at `root`.
    ///
    /// The root directory and layout are created when missing. Opening clears
    /// the ephemeral tree and stale temporary records, verifies that no layout
    /// component is a symbolic link and probes root writability. Persistent
    /// namespaces are left intact.
    ///
    /// # Errors
    ///
    /// Returns [`StorageErrorCode::InvalidConfig`] for invalid limits or a root
    /// that is not a directory,
    /// [`StorageErrorCode::PathEscape`] for a symbolic link layout component,
    /// and [`StorageErrorCode::Unavailable`] when the root or layout cannot be
    /// inspected, created, cleared or probed for writes.
    pub fn open(root: impl Into<PathBuf>, limits: StorageLimits) -> Result<Self, StorageError> {
        limits.validate()?;
        let requested_root = root.into();
        if requested_root.as_os_str().is_empty() {
            return Err(StorageError::new(
                StorageErrorCode::InvalidConfig,
                "the storage root path must not be empty",
            ));
        }
        match fs::metadata(&requested_root) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(StorageError::new(
                    StorageErrorCode::InvalidConfig,
                    format!(
                        "storage root `{}` is not a directory",
                        requested_root.display()
                    ),
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(&requested_root).map_err(|error| {
                    unavailable(format!(
                        "cannot create storage root `{}`: {error}",
                        requested_root.display()
                    ))
                })?;
            }
            Err(error) => {
                return Err(unavailable(format!(
                    "cannot inspect storage root `{}`: {error}",
                    requested_root.display()
                )));
            }
        }
        let root = fs::canonicalize(&requested_root).map_err(|error| {
            unavailable(format!(
                "cannot resolve storage root `{}`: {error}",
                requested_root.display()
            ))
        })?;
        let metadata = fs::metadata(&root).map_err(|error| {
            unavailable(format!(
                "cannot inspect storage root `{}`: {error}",
                root.display()
            ))
        })?;
        if !metadata.is_dir() {
            return Err(StorageError::new(
                StorageErrorCode::InvalidConfig,
                format!("storage root `{}` is not a directory", root.display()),
            ));
        }

        let layout = ensure_dir_child(&root, LAYOUT_DIR, "storage layout")?;
        let persistent_root =
            ensure_dir_child(&layout, PERSISTENT_DIR, "persistent storage layout")?;
        let ephemeral_root = ensure_dir_child(&layout, EPHEMERAL_DIR, "ephemeral storage layout")?;
        let temp_root = ensure_dir_child(&layout, TEMP_DIR, "storage temp layout")?;
        reset_directory(&ephemeral_root, "ephemeral storage")?;
        reset_directory(&temp_root, "storage temp")?;
        probe_writable(&temp_root)?;

        let backend_id = NEXT_BACKEND_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            root,
            persistent_root,
            ephemeral_root,
            temp_root,
            limits,
            backend_id,
            inner: Mutex::new(Inner::new()),
        })
    }

    /// Returns the canonical configured root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the configured per-namespace limits.
    pub const fn limits(&self) -> &StorageLimits {
        &self.limits
    }

    fn authorize(
        &self,
        inner: &Inner,
        access: &StorageAccess,
    ) -> Result<AccessRecord, StorageError> {
        if access.backend_id() != self.backend_id {
            return Err(access_denied(
                "the storage access was not issued by this storage backend",
            ));
        }
        let state = inner.accesses.get(&access.access_id()).ok_or_else(|| {
            access_denied("the storage access is unknown or was not issued by this backend")
        })?;
        let record = match state {
            AccessState::Active(record) => record,
            AccessState::Revoked(_) => {
                return Err(revoked(
                    "the storage access has been revoked or its instance stopped",
                ));
            }
        };
        if record.app_id != access.app_id()
            || record.instance_id != access.instance_id()
            || record.scope != access.scope()
        {
            return Err(access_denied(
                "the storage access does not match the namespace authority issued by this backend",
            ));
        }
        Ok(record.clone())
    }

    fn namespace_dir(
        &self,
        record: &AccessRecord,
        create: bool,
    ) -> Result<Option<PathBuf>, StorageError> {
        match record.scope {
            StorageScope::App => confined_dir_chain(
                &self.persistent_root,
                &[record.app_id.as_str()],
                create,
                "persistent storage namespace",
            ),
            StorageScope::Instance => confined_dir_chain(
                &self.ephemeral_root,
                &[record.app_id.as_str(), record.instance_id.as_str()],
                create,
                "ephemeral storage namespace",
            ),
        }
    }

    fn verify_confined_namespace(&self, namespace: &Path) -> Result<(), StorageError> {
        let canonical = fs::canonicalize(namespace).map_err(|error| {
            unavailable(format!(
                "cannot resolve storage namespace `{}`: {error}",
                namespace.display()
            ))
        })?;
        if !canonical.starts_with(&self.root) {
            return Err(path_escape(format!(
                "storage namespace `{}` resolves outside storage root `{}`",
                namespace.display(),
                self.root.display()
            )));
        }
        Ok(())
    }

    fn remove_ephemeral_namespace(
        &self,
        app_id: &str,
        instance_id: &str,
    ) -> Result<(), StorageError> {
        let app_dir = self.ephemeral_root.join(app_id);
        match inspect_path(&app_dir)? {
            PathState::Missing => return Ok(()),
            PathState::Dir => {}
            PathState::File | PathState::Other => {
                return Err(invalid_data(format!(
                    "ephemeral storage layout component `{}` is not a directory",
                    app_dir.display()
                )));
            }
        }
        let instance_dir = app_dir.join(instance_id);
        match inspect_path(&instance_dir)? {
            PathState::Missing => return Ok(()),
            PathState::Dir => {}
            PathState::File | PathState::Other => {
                return Err(invalid_data(format!(
                    "ephemeral storage namespace `{}` is not a directory",
                    instance_dir.display()
                )));
            }
        }
        fs::remove_dir_all(&instance_dir).map_err(|error| {
            unavailable(format!(
                "cannot clear ephemeral storage namespace `{}`: {error}",
                instance_dir.display()
            ))
        })?;
        let _removed = fs::remove_dir(&app_dir);
        Ok(())
    }
}

impl StorageBackend for FileStorageBackend {
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        scope: StorageScope,
    ) -> Result<StorageAccess, StorageError> {
        validate_app_id(app_id)?;
        validate_instance_id(instance_id)?;
        let mut inner = lock(&self.inner);
        if inner
            .stopped_instances
            .contains(&(app_id.to_owned(), instance_id.to_owned()))
        {
            return Err(revoked(
                "the app instance has stopped and cannot receive a new storage access",
            ));
        }
        let record = AccessRecord {
            app_id: app_id.to_owned(),
            instance_id: instance_id.to_owned(),
            scope,
        };
        let namespace = self
            .namespace_dir(&record, true)?
            .ok_or_else(|| unavailable("the storage namespace directory could not be created"))?;
        self.verify_confined_namespace(&namespace)?;
        let access_id = inner
            .next_access
            .checked_add(1)
            .ok_or_else(|| unavailable("the storage access identity space is exhausted"))?;
        inner.next_access = access_id;
        let _previous = inner
            .accesses
            .insert(access_id, AccessState::Active(record));
        Ok(StorageAccess::new(
            self.backend_id,
            access_id,
            app_id.to_owned(),
            instance_id.to_owned(),
            scope,
        ))
    }

    fn revoke_access(&self, access: &StorageAccess) -> bool {
        if access.backend_id() != self.backend_id {
            return false;
        }
        let mut inner = lock(&self.inner);
        let Some(state) = inner.accesses.get_mut(&access.access_id()) else {
            return false;
        };
        let record = match state {
            AccessState::Active(record)
                if record.app_id == access.app_id()
                    && record.instance_id == access.instance_id()
                    && record.scope == access.scope() =>
            {
                record.clone()
            }
            AccessState::Active(_) | AccessState::Revoked(_) => return false,
        };
        *state = AccessState::Revoked(record);
        true
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, StorageError> {
        validate_app_id(app_id)?;
        validate_instance_id(instance_id)?;
        let mut inner = lock(&self.inner);
        let _inserted = inner
            .stopped_instances
            .insert((app_id.to_owned(), instance_id.to_owned()));
        let mut revoked_count = 0usize;
        for state in inner.accesses.values_mut() {
            let matches = match state {
                AccessState::Active(record) => {
                    record.app_id == app_id && record.instance_id == instance_id
                }
                AccessState::Revoked(_) => false,
            };
            if matches {
                let record = match state {
                    AccessState::Active(record) => record.clone(),
                    AccessState::Revoked(record) => record.clone(),
                };
                *state = AccessState::Revoked(record);
                revoked_count += 1;
            }
        }
        self.remove_ephemeral_namespace(app_id, instance_id)?;
        Ok(revoked_count)
    }

    fn read(&self, access: &StorageAccess, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let inner = lock(&self.inner);
        let record = self.authorize(&inner, access)?;
        let segments = validate_key(key, self.limits.max_key_bytes())?;
        let Some(namespace) = self.namespace_dir(&record, false)? else {
            return Ok(None);
        };
        let Some(path) = resolve_existing_key(&namespace, &segments)? else {
            return Ok(None);
        };
        let value = read_record_file(&path, key, &self.limits)?;
        Ok(Some(value))
    }

    fn write(&self, access: &StorageAccess, key: &str, value: &[u8]) -> Result<(), StorageError> {
        let inner = lock(&self.inner);
        let record = self.authorize(&inner, access)?;
        let segments = validate_key(key, self.limits.max_key_bytes())?;
        if value.len() > self.limits.max_value_bytes() {
            return Err(quota_exceeded(format!(
                "the storage value exceeds the {} byte per-value limit",
                self.limits.max_value_bytes()
            )));
        }
        let encoded = encode_record(key, value, &self.limits)?;
        let namespace = self
            .namespace_dir(&record, true)?
            .ok_or_else(|| unavailable("the storage namespace directory could not be created"))?;
        let existing = scan_namespace(&namespace, &self.limits)?;
        let previous = existing.iter().find(|entry| entry.key == key);
        let old_value_bytes = previous.map_or(0, |entry| entry.value_bytes);
        let current_bytes: usize = existing.iter().map(|entry| entry.value_bytes).sum();
        let required_bytes = current_bytes
            .checked_sub(old_value_bytes)
            .and_then(|bytes| bytes.checked_add(value.len()));
        let required_keys = if previous.is_some() {
            Some(existing.len())
        } else {
            existing.len().checked_add(1)
        };
        let (Some(required_bytes), Some(required_keys)) = (required_bytes, required_keys) else {
            return Err(quota_exceeded(
                "the storage namespace quota arithmetic overflowed",
            ));
        };
        if required_bytes > self.limits.max_namespace_bytes() {
            return Err(quota_exceeded(format!(
                "the storage write would exceed the {} byte namespace limit",
                self.limits.max_namespace_bytes()
            )));
        }
        if required_keys > self.limits.max_keys() {
            return Err(quota_exceeded(format!(
                "the storage write would exceed the {} key namespace limit",
                self.limits.max_keys()
            )));
        }
        let target = prepare_write_target(&namespace, &segments)?;
        write_atomic_record(&self.temp_root, &target, &encoded)
    }

    fn delete(&self, access: &StorageAccess, key: &str) -> Result<bool, StorageError> {
        let inner = lock(&self.inner);
        let record = self.authorize(&inner, access)?;
        let segments = validate_key(key, self.limits.max_key_bytes())?;
        let Some(namespace) = self.namespace_dir(&record, false)? else {
            return Ok(false);
        };
        let Some(path) = resolve_existing_key(&namespace, &segments)? else {
            return Ok(false);
        };
        match fs::remove_file(&path) {
            Ok(()) => {
                prune_empty_parents(&namespace, &segments);
                Ok(true)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(unavailable(format!(
                "cannot delete stored value `{}`: {error}",
                path.display()
            ))),
        }
    }

    fn exists(&self, access: &StorageAccess, key: &str) -> Result<bool, StorageError> {
        let inner = lock(&self.inner);
        let record = self.authorize(&inner, access)?;
        let segments = validate_key(key, self.limits.max_key_bytes())?;
        let Some(namespace) = self.namespace_dir(&record, false)? else {
            return Ok(false);
        };
        Ok(resolve_existing_key(&namespace, &segments)?.is_some())
    }

    fn list(
        &self,
        access: &StorageAccess,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StorageEntry>, StorageError> {
        let inner = lock(&self.inner);
        let record = self.authorize(&inner, access)?;
        if let Some(prefix) = prefix {
            validate_prefix(prefix, self.limits.max_key_bytes())?;
        }
        if limit == 0 || limit > self.limits.max_list_entries() {
            return Err(invalid_argument(format!(
                "the storage list limit must be between 1 and {}",
                self.limits.max_list_entries()
            )));
        }
        let Some(namespace) = self.namespace_dir(&record, false)? else {
            return Ok(Vec::new());
        };
        let entries = scan_namespace(&namespace, &self.limits)?;
        let entries = entries
            .into_iter()
            .filter(|entry| prefix.is_none_or(|prefix| entry.key.starts_with(prefix)))
            .take(limit)
            .map(|entry| StorageEntry::new(entry.key, entry.value_bytes))
            .collect();
        Ok(entries)
    }
}

fn write_atomic_record(temp_root: &Path, target: &Path, record: &[u8]) -> Result<(), StorageError> {
    let (temp_path, mut file) = create_temp_file(temp_root)?;
    let write_result = file.write_all(record).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(unavailable(format!(
            "cannot write temporary storage record for `{}`: {error}",
            target.display()
        )));
    }
    replace_file(&temp_path, target)
}

fn create_temp_file(temp_root: &Path) -> Result<(PathBuf, File), StorageError> {
    for _ in 0..TEMP_FILE_ATTEMPTS {
        let counter = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temp_path = temp_root.join(format!(
            ".freya-storage-{}-{counter}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(unavailable(format!(
                    "cannot create a temporary storage record in `{}`: {error}",
                    temp_root.display()
                )));
            }
        }
    }
    Err(unavailable(format!(
        "cannot allocate a unique temporary storage record in `{}`",
        temp_root.display()
    )))
}

fn replace_file(temp_path: &Path, target: &Path) -> Result<(), StorageError> {
    match fs::rename(temp_path, target) {
        Ok(()) => Ok(()),
        Err(error) => {
            #[cfg(windows)]
            {
                if target.exists() {
                    return replace_existing_file_on_windows(temp_path, target, error);
                }
            }
            let _ = fs::remove_file(temp_path);
            Err(unavailable(format!(
                "cannot atomically replace stored value `{}`: {error}",
                target.display()
            )))
        }
    }
}

#[cfg(windows)]
fn replace_existing_file_on_windows(
    temp_path: &Path,
    target: &Path,
    rename_error: std::io::Error,
) -> Result<(), StorageError> {
    match fs::remove_file(target) {
        Ok(()) => {}
        Err(remove_error) => {
            let _ = fs::remove_file(temp_path);
            return Err(unavailable(format!(
                "cannot replace stored value `{}`: {rename_error}; cannot remove the previous value: {remove_error}",
                target.display()
            )));
        }
    }
    match fs::rename(temp_path, target) {
        Ok(()) => Ok(()),
        Err(retry_error) => {
            let _ = fs::remove_file(temp_path);
            Err(unavailable(format!(
                "cannot replace stored value `{}`: {retry_error}",
                target.display()
            )))
        }
    }
}

fn prune_empty_parents(namespace: &Path, segments: &[&str]) {
    let Some((_, parents)) = segments.split_last() else {
        return;
    };
    let mut current = namespace.to_path_buf();
    for segment in parents {
        current.push(segment);
    }
    for _ in 0..parents.len() {
        if fs::remove_dir(&current).is_err() {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == namespace || !parent.starts_with(namespace) {
            break;
        }
        current = parent.to_path_buf();
    }
}

fn reset_directory(path: &Path, context: &str) -> Result<(), StorageError> {
    fs::remove_dir_all(path).map_err(|error| {
        unavailable(format!(
            "cannot clear {context} directory `{}`: {error}",
            path.display()
        ))
    })?;
    fs::create_dir(path).map_err(|error| {
        unavailable(format!(
            "cannot recreate {context} directory `{}`: {error}",
            path.display()
        ))
    })
}

fn probe_writable(temp_root: &Path) -> Result<(), StorageError> {
    for _ in 0..TEMP_FILE_ATTEMPTS {
        let counter = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let probe = temp_root.join(format!(".freya-probe-{}-{counter}", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&probe) {
            Ok(file) => {
                drop(file);
                fs::remove_file(&probe).map_err(|error| {
                    unavailable(format!(
                        "cannot remove the storage root write probe `{}`: {error}",
                        probe.display()
                    ))
                })?;
                return Ok(());
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(unavailable(format!(
                    "the storage root `{}` is not writable: {error}",
                    temp_root.display()
                )));
            }
        }
    }
    Err(unavailable(format!(
        "cannot allocate a unique write probe in storage root `{}`",
        temp_root.display()
    )))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn access_denied(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::AccessDenied, message)
}

fn revoked(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::Revoked, message)
}

fn quota_exceeded(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::QuotaExceeded, message)
}

fn invalid_argument(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::InvalidArgument, message)
}

fn invalid_data(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::InvalidData, message)
}

fn path_escape(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::PathEscape, message)
}

fn unavailable(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorCode::Unavailable, message)
}
