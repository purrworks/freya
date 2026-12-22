//! File-backed durable [`EventLogStore`] with fail-closed restart recovery.
//!
//! The store owns one explicit root directory and one append-only log file at
//! `<root>/eventlog.v1.jsonl`. Each line is one complete `eventlog/v1` JSON
//! record encoded by [`EventLogJsonCodec`] and terminated by a single LF byte.
//! Opening the store creates the root directory and log file when missing and
//! rejects a root that is not a directory.
//!
//! # Durability and recovery policy
//!
//! [`EventLogStore::append_entry`] writes one complete record line and calls
//! `sync_all` before returning success. If the write or sync fails, the store
//! attempts to truncate the file back to the pre-append length so a detected
//! failure does not leave a partial record behind, and reports
//! [`RuntimeErrorCode::EventLogUnavailable`].
//!
//! Recovery is fail-closed: [`EventLogStore::load_entries`] validates every
//! line through the codec and the event log service revalidates entry
//! ordering. A corrupted line, invalid UTF-8, record beyond the codec byte
//! bound, missing final newline (a torn tail), unsupported schema version,
//! duplicate or non-contiguous stream sequence or duplicate/non-monotonic
//! event identity is rejected with a structured error instead of truncating or
//! discarding stored facts. No silent data loss is performed.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use freya_lua_host::ValueLimits;

use crate::error::{RuntimeError, RuntimeErrorCode};

use super::codec::{EventLogCodec, EventLogJsonCodec};
use super::event::EventLogEntry;
use super::store::EventLogStore;

/// File-backed store for one durable `eventlog/v1` log directory.
///
/// The store uses one documented append-only log file named
/// [`FileEventLogStore::FILE_NAME`] under its root directory. It serializes
/// appends in-process, syncs each appended record before returning and reads
/// records with a bounded record size and entry limit. One active store is
/// expected per root because the file format has no cross-process lock. It
/// executes no Lua or provider code and never talks to the Host Capability
/// Broker.
#[derive(Debug)]
pub struct FileEventLogStore {
    root: PathBuf,
    log_path: PathBuf,
    codec: EventLogJsonCodec,
    write_lock: Mutex<()>,
}

impl FileEventLogStore {
    /// File name of the append-only `eventlog/v1` log under the root
    /// directory.
    pub const FILE_NAME: &'static str = "eventlog.v1.jsonl";

    /// Opens or creates a file-backed event log store at `root`.
    ///
    /// The root directory and the append-only log file are created when
    /// missing; an existing path that is not a directory is rejected. The
    /// default [`ValueLimits`] are used for payload validation.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::EventLogUnavailable`] when the root
    /// directory or log file cannot be inspected, created or opened.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, RuntimeError> {
        Self::with_codec(root.into(), EventLogJsonCodec::new())
    }

    /// Opens or creates a file-backed event log store with explicit payload
    /// limits.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when a value limit is
    /// zero and [`RuntimeErrorCode::EventLogUnavailable`] when the root
    /// directory or log file cannot be inspected, created or opened.
    pub fn open_with_value_limits(
        root: impl Into<PathBuf>,
        value_limits: ValueLimits,
    ) -> Result<Self, RuntimeError> {
        let codec = EventLogJsonCodec::with_value_limits(value_limits)?;
        Self::with_codec(root.into(), codec)
    }

    fn with_codec(root: PathBuf, codec: EventLogJsonCodec) -> Result<Self, RuntimeError> {
        match fs::metadata(&root) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(unavailable(format!(
                    "event log root `{}` is not a directory",
                    root.display()
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(&root).map_err(|error| {
                    unavailable(format!(
                        "cannot create event log root `{}`: {error}",
                        root.display()
                    ))
                })?;
            }
            Err(error) => {
                return Err(unavailable(format!(
                    "cannot inspect event log root `{}`: {error}",
                    root.display()
                )));
            }
        }
        let log_path = root.join(Self::FILE_NAME);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|error| {
                unavailable(format!(
                    "cannot open event log file `{}`: {error}",
                    log_path.display()
                ))
            })?;
        drop(file);
        Ok(Self {
            root,
            log_path,
            codec,
            write_lock: Mutex::new(()),
        })
    }

    /// Returns the configured event log root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the path of the append-only event log file.
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }
}

impl EventLogStore for FileEventLogStore {
    fn load_entries(&self, limit: usize) -> Result<Vec<EventLogEntry>, RuntimeError> {
        let file = match File::open(&self.log_path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(unavailable(format!(
                    "cannot open event log file `{}`: {error}",
                    self.log_path.display()
                )));
            }
        };
        let mut reader = BufReader::new(file);
        let mut entries = Vec::new();
        loop {
            let line = match read_record_line(&mut reader, EventLogJsonCodec::MAX_RECORD_BYTES) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => return Err(with_file_context(&self.log_path, error)),
            };
            if entries.len() >= limit {
                return Err(event_log_full(format!(
                    "stored event log `{}` exceeds the {limit} entry capacity limit",
                    self.log_path.display()
                )));
            }
            if line.is_empty() {
                return Err(invalid(format!(
                    "event log file `{}` contains an empty record line",
                    self.log_path.display()
                )));
            }
            let text = String::from_utf8(line).map_err(|_| {
                invalid(format!(
                    "event log file `{}` contains a non-UTF-8 record",
                    self.log_path.display()
                ))
            })?;
            let entry = self
                .codec
                .decode(&text)
                .map_err(|error| with_file_context(&self.log_path, error))?;
            entries.push(entry);
        }
        Ok(entries)
    }

    fn append_entry(&self, entry: &EventLogEntry) -> Result<(), RuntimeError> {
        let encoded = self
            .codec
            .encode(entry)
            .map_err(|error| with_file_context(&self.log_path, error))?;
        if encoded.as_bytes().contains(&b'\n') {
            return Err(invalid(format!(
                "event log file `{}` refuses an encoded record containing a raw newline",
                self.log_path.display()
            )));
        }
        let _guard = lock(&self.write_lock);
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.log_path)
            .map_err(|error| {
                unavailable(format!(
                    "cannot open event log file `{}` for append: {error}",
                    self.log_path.display()
                ))
            })?;
        let start = file.seek(SeekFrom::End(0)).map_err(|error| {
            unavailable(format!(
                "cannot seek event log file `{}` for append: {error}",
                self.log_path.display()
            ))
        })?;
        let mut record = Vec::with_capacity(encoded.len() + 1);
        record.extend_from_slice(encoded.as_bytes());
        record.push(b'\n');
        let result = file.write_all(&record).and_then(|()| file.sync_all());
        if let Err(error) = result {
            let _ = file.set_len(start);
            let _ = file.sync_all();
            return Err(unavailable(format!(
                "cannot append to event log file `{}`: {error}",
                self.log_path.display()
            )));
        }
        Ok(())
    }
}

/// Reads one LF-terminated record line with a bounded record size.
///
/// A non-empty final fragment without a terminating LF is a torn tail and is
/// rejected fail-closed; a completely empty file or a clean EOF after a
/// newline yields `None`.
fn read_record_line(
    reader: &mut BufReader<File>,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, RuntimeError> {
    let mut line = Vec::new();
    loop {
        let buffer = reader
            .fill_buf()
            .map_err(|error| unavailable(format!("cannot read event log file: {error}")))?;
        if buffer.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            return Err(invalid(
                "event log ends with an incomplete record (torn tail); refusing to truncate stored facts",
            ));
        }
        if let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            if line.len().saturating_add(newline) > max_bytes {
                return Err(invalid(format!(
                    "event log record exceeds the {max_bytes} byte limit"
                )));
            }
            line.extend_from_slice(&buffer[..newline]);
            reader.consume(newline + 1);
            return Ok(Some(line));
        }
        if line.len().saturating_add(buffer.len()) > max_bytes {
            return Err(invalid(format!(
                "event log record exceeds the {max_bytes} byte limit"
            )));
        }
        let consumed = buffer.len();
        line.extend_from_slice(buffer);
        reader.consume(consumed);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn with_file_context(path: &Path, error: RuntimeError) -> RuntimeError {
    RuntimeError::new(
        error.code(),
        format!("event log file `{}`: {}", path.display(), error.message()),
    )
}

fn unavailable(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::EventLogUnavailable, message)
}

fn invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::EventLogInvalid, message)
}

fn event_log_full(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::EventLogFull, message)
}
