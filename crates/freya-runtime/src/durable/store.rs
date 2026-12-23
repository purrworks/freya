//! Replaceable storage boundary for the durable `eventlog/v1` event log.
//!
//! [`EventLogStore`] is the storage seam below [`EventLogService`]: it owns
//! only durable record persistence and returns structured runtime errors. It
//! performs no event vocabulary validation, sequence assignment, quota policy,
//! Lua execution, provider work or Host Capability Broker interaction. The
//! service validates records, assigns per-stream sequences and event
//! identities, and only then calls the store with one complete validated
//! entry.
//!
//! [`EventLogService`]: super::EventLogService

use super::event::EventLogEntry;
use crate::error::RuntimeError;

/// Durable record storage for the runtime event log service.
///
/// Implementations store complete, already validated [`EventLogEntry`] values
/// and return them in durable append order on load. A store must never
/// silently drop or rewrite a stored entry: an unreadable, malformed or
/// oversized stored log must fail with a structured [`RuntimeError`] instead.
pub trait EventLogStore: Send + Sync {
    /// Loads up to `limit` stored entries in durable append order.
    ///
    /// An empty or not-yet-created log loads as an empty vector. When more
    /// than `limit` entries are stored the implementation returns
    /// [`RuntimeErrorCode::EventLogFull`](crate::RuntimeErrorCode::EventLogFull)
    /// rather than reading an unbounded log.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::EventLogInvalid`](crate::RuntimeErrorCode::EventLogInvalid)
    /// for malformed, torn or unsupported stored records,
    /// [`RuntimeErrorCode::EventLogUnsupported`](crate::RuntimeErrorCode::EventLogUnsupported)
    /// for an unsupported stored schema version,
    /// [`RuntimeErrorCode::EventLogFull`](crate::RuntimeErrorCode::EventLogFull)
    /// when the stored log exceeds `limit`, and
    /// [`RuntimeErrorCode::EventLogUnavailable`](crate::RuntimeErrorCode::EventLogUnavailable)
    /// when the backing storage cannot be read.
    fn load_entries(&self, limit: usize) -> Result<Vec<EventLogEntry>, RuntimeError>;

    /// Durably appends one validated entry.
    ///
    /// The entry's stream sequence and event identity were assigned by the
    /// service. A successful return means the entry has been persisted before
    /// the service publishes it in memory; on failure the service does not
    /// advance its sequence, identity or quota state.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::EventLogInvalid`](crate::RuntimeErrorCode::EventLogInvalid)
    /// when the entry cannot be represented by the storage encoding and
    /// [`RuntimeErrorCode::EventLogUnavailable`](crate::RuntimeErrorCode::EventLogUnavailable)
    /// when the entry cannot be written durably.
    fn append_entry(&self, entry: &EventLogEntry) -> Result<(), RuntimeError>;
}
