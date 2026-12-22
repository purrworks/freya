//! Profile config storage seam and atomic file-backed adapter.
//!
//! The configuration adapter boundary composes a [`ProfileCodec`] with a
//! [`ProfileStorage`]. [`ProfileFileStorage`] reads a bounded UTF-8 document
//! from an explicit path and writes it through a temporary file in the same
//! directory followed by a rename, so a failed write does not leave a partial
//! target document behind. [`ProfileFileAdapter`] pairs that storage with the
//! closed `profile/v1` [`ProfileJsonCodec`].
//!
//! Every filesystem or path failure is returned as a structured
//! [`RuntimeError`] with [`RuntimeErrorCode::ProfileIo`] for unreadable,
//! unwritable or unusable paths and [`RuntimeErrorCode::ProfileInvalid`] for
//! oversized or non-UTF-8 content. Storage never panics, creates parent
//! directories, executes Lua or provider code or touches the Host Capability
//! Broker.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{RuntimeError, RuntimeErrorCode};

use super::codec::{ProfileCodec, ProfileJsonCodec};
use super::store::ProfileStore;

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);
const TEMP_FILE_ATTEMPTS: usize = 8;

/// Storage seam for an encoded profile configuration document.
///
/// Implementations own only byte/text storage and return structured runtime
/// errors. They perform no profile parsing, merging, Lua execution, provider
/// construction or capability work.
pub trait ProfileStorage {
    /// Reads the encoded document, rejecting content larger than `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileIo`] when the storage cannot be read,
    /// including a missing path, and [`RuntimeErrorCode::ProfileInvalid`] when
    /// the content exceeds `max_bytes` or is not valid UTF-8.
    fn read(&self, max_bytes: usize) -> Result<String, RuntimeError>;

    /// Writes the encoded document, replacing any previous document.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProfileIo`] when the document cannot be
    /// written or atomically replaced.
    fn write(&self, encoded: &str) -> Result<(), RuntimeError>;
}

/// File-backed profile storage for one explicit profile document path.
///
/// Reads are bounded by the caller-supplied byte limit. Writes create a unique
/// temporary file in the target file's parent directory, write and sync the
/// complete encoded document, then rename it onto the target path. A failed
/// write removes the temporary file and returns [`RuntimeErrorCode::ProfileIo`].
/// The adapter never creates parent directories and never writes outside the
/// target directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileFileStorage {
    path: PathBuf,
}

impl ProfileFileStorage {
    /// Creates file storage for the profile document at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Returns the configured profile document path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl ProfileStorage for ProfileFileStorage {
    fn read(&self, max_bytes: usize) -> Result<String, RuntimeError> {
        let path = &self.path;
        let file = File::open(path).map_err(|error| {
            io_error(format!(
                "cannot open profile file `{}`: {error}",
                path.display()
            ))
        })?;
        let mut reader = file.take(max_bytes_as_u64(max_bytes));
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).map_err(|error| {
            io_error(format!(
                "cannot read profile file `{}`: {error}",
                path.display()
            ))
        })?;
        if bytes.len() > max_bytes {
            return Err(invalid(format!(
                "profile file `{}` exceeds the {max_bytes} byte limit",
                path.display()
            )));
        }
        String::from_utf8(bytes).map_err(|_| {
            invalid(format!(
                "profile file `{}` is not valid UTF-8",
                path.display()
            ))
        })
    }

    fn write(&self, encoded: &str) -> Result<(), RuntimeError> {
        let path = &self.path;
        if path.file_name().is_none() {
            return Err(io_error(format!(
                "profile file path `{}` does not name a file",
                path.display()
            )));
        }
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let (temp_path, mut file) = create_temp_file(parent)?;
        let write_result = file
            .write_all(encoded.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(io_error(format!(
                "cannot write temporary profile file for `{}`: {error}",
                path.display()
            )));
        }
        replace_file(&temp_path, path)
    }
}

/// Config adapter seam that loads and saves a profile store document.
///
/// This is the explicit serialization/storage boundary between runtime
/// services and host configuration persistence. Implementations compose a
/// codec with storage and return structured [`RuntimeError`] values; core
/// profile services never depend on a serialization format or filesystem path.
pub trait ProfileConfigAdapter {
    /// Loads and decodes the stored profile store.
    ///
    /// # Errors
    ///
    /// Returns the structured storage and codec errors of the adapter.
    fn load(&self) -> Result<ProfileStore, RuntimeError>;

    /// Encodes and saves the profile store.
    ///
    /// # Errors
    ///
    /// Returns the structured codec and storage errors of the adapter.
    fn save(&self, store: &ProfileStore) -> Result<(), RuntimeError>;
}

/// File-backed JSON config adapter for a `profile/v1` profile store.
///
/// This adapter pairs [`ProfileFileStorage`] with [`ProfileJsonCodec`]. Loads
/// read a bounded UTF-8 document and decode it fail-closed; saves encode and
/// validate the store first and then atomically replace the target file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileFileAdapter {
    storage: ProfileFileStorage,
    codec: ProfileJsonCodec,
}

impl ProfileFileAdapter {
    /// Creates a file-backed JSON profile adapter for `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            storage: ProfileFileStorage::new(path),
            codec: ProfileJsonCodec::new(),
        }
    }

    /// Returns the configured profile document path.
    pub fn path(&self) -> &Path {
        self.storage.path()
    }
}

impl ProfileConfigAdapter for ProfileFileAdapter {
    fn load(&self) -> Result<ProfileStore, RuntimeError> {
        let encoded = self.storage.read(ProfileJsonCodec::MAX_DOCUMENT_BYTES)?;
        self.codec.decode(&encoded)
    }

    fn save(&self, store: &ProfileStore) -> Result<(), RuntimeError> {
        let encoded = self.codec.encode(store)?;
        self.storage.write(&encoded)
    }
}

fn create_temp_file(parent: &Path) -> Result<(PathBuf, File), RuntimeError> {
    for _ in 0..TEMP_FILE_ATTEMPTS {
        let counter = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(
            ".freya-profile-{}-{counter}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(io_error(format!(
                    "cannot create temporary profile file in `{}`: {error}",
                    parent.display()
                )));
            }
        }
    }
    Err(io_error(format!(
        "cannot allocate a unique temporary profile file in `{}`",
        parent.display()
    )))
}

fn replace_file(temp_path: &Path, target: &Path) -> Result<(), RuntimeError> {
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
            Err(io_error(format!(
                "cannot replace profile file `{}`: {error}",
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
) -> Result<(), RuntimeError> {
    match fs::remove_file(target) {
        Ok(()) => {}
        Err(remove_error) => {
            let _ = fs::remove_file(temp_path);
            return Err(io_error(format!(
                "cannot replace profile file `{}`: {rename_error}; cannot remove previous file: {remove_error}",
                target.display()
            )));
        }
    }
    match fs::rename(temp_path, target) {
        Ok(()) => Ok(()),
        Err(retry_error) => {
            let _ = fs::remove_file(temp_path);
            Err(io_error(format!(
                "cannot replace profile file `{}`: {retry_error}",
                target.display()
            )))
        }
    }
}

fn max_bytes_as_u64(max_bytes: usize) -> u64 {
    u64::try_from(max_bytes)
        .ok()
        .and_then(|limit| limit.checked_add(1))
        .unwrap_or(u64::MAX)
}

fn io_error(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ProfileIo, message)
}

fn invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ProfileInvalid, message)
}
