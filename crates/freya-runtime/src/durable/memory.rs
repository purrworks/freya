//! In-memory [`EventLogStore`] for tests and ephemeral runtimes.
//!
//! The in-memory store keeps validated entries in append order behind a mutex.
//! It provides no durability across process restart; hosts that need durable
//! facts configure a file-backed store or another [`EventLogStore`]
//! implementation.

use std::sync::{Mutex, MutexGuard};

use crate::error::{RuntimeError, RuntimeErrorCode};

use super::event::EventLogEntry;
use super::store::EventLogStore;

/// Volatile in-memory event log store.
///
/// Appends clone one validated entry into an in-process vector; loads return
/// a bounded clone of the stored entries and reject a limit smaller than the
/// stored log with [`RuntimeErrorCode::EventLogFull`]. The store never
/// interprets event kinds or payloads and never grants authority.
#[derive(Debug, Default)]
pub struct MemoryEventLogStore {
    entries: Mutex<Vec<EventLogEntry>>,
}

impl MemoryEventLogStore {
    /// Creates an empty in-memory event log store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl EventLogStore for MemoryEventLogStore {
    fn load_entries(&self, limit: usize) -> Result<Vec<EventLogEntry>, RuntimeError> {
        let entries = lock(&self.entries);
        if entries.len() > limit {
            return Err(RuntimeError::new(
                RuntimeErrorCode::EventLogFull,
                format!(
                    "the stored event log has {} entries, exceeding the {limit} entry load limit",
                    entries.len()
                ),
            ));
        }
        Ok(entries.clone())
    }

    fn append_entry(&self, entry: &EventLogEntry) -> Result<(), RuntimeError> {
        lock(&self.entries).push(entry.clone());
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
