//! Durable `eventlog/v1` runtime service, sequence allocation and quotas.
//!
//! [`EventLogService`] is the application-neutral durable event log service.
//! It validates semantic events, assigns per-stream [`EventSequence`] numbers
//! and opaque [`LogEventId`] identities atomically under one lock, enforces
//! payload and storage quotas and reads bounded pages by cursor through a
//! replaceable [`EventLogStore`] boundary.
//!
//! # Sequence, identity and recovery rules
//!
//! - A stream's first entry receives [`EventSequence::FIRST`] (`1`); every
//!   append to the same `(instance, stream)` increments it by one. Sequences
//!   have no meaning across streams and never wrap.
//! - Event identities are allocated globally in append order and strictly
//!   increase across the durable log. A recovered log must reproduce both
//!   invariants: a duplicate, out-of-order, zero or gap sequence, an unknown or
//!   transient kind, an unsupported schema version or a duplicate or
//!   non-monotonic event identity is rejected fail-closed.
//! - Quotas bound entries per stream, streams per instance and total stored
//!   entries, and a rejected append leaves the sequence, event identity and
//!   stored log unchanged. A failed store append also leaves in-memory state
//!   unchanged so a retry allocates the same next sequence and identity.
//! - Reads validate a non-zero, bounded limit ([`EventLogLimits`]) and return
//!   entries with a sequence strictly after the supplied cursor, in ascending
//!   sequence order, never more than the requested limit.
//!
//! The service is generic platform infrastructure: it carries no chat,
//! conversation, persona, agent-loop or subagent semantics. App-specific
//! projection schemas and reducers remain later milestones.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::ValueLimits;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;

use super::event::{validate_entry, validate_kind, EventLogEntry, EventLogKind};
use super::file::FileEventLogStore;
use super::identity::{
    validate_label, EventSequence, EventStreamId, LogEventId, MAX_INSTANCE_ID_BYTES,
};
use super::memory::MemoryEventLogStore;
use super::store::EventLogStore;

/// Default maximum number of durable entries stored per event stream.
const DEFAULT_MAX_ENTRIES_PER_STREAM: usize = 4096;

/// Default maximum number of event streams stored per app instance.
///
/// The runtime owns one durable stream per run (`run:<run_id>`) and per job
/// (`job:<n>`), so the default matches the global stored-entry quota instead of
/// exhausting after a few hundred lifecycle tasks. Hosts that need tighter
/// bounds configure explicit [`EventLogLimits`].
const DEFAULT_MAX_STREAMS_PER_INSTANCE: usize = 65_536;

/// Default maximum number of entries returned by one bounded read.
const DEFAULT_MAX_READ_ENTRIES: usize = 256;

/// Default maximum number of durable entries stored across the whole log.
const DEFAULT_MAX_STORED_ENTRIES: usize = 65_536;

/// Capacity, payload and read limits for an [`EventLogService`].
///
/// Every bound is explicit and non-zero. Quotas reject appends and recovery
/// with [`RuntimeErrorCode::EventLogFull`] instead of growing without bound;
/// payload limits reject malformed or oversized entries with
/// [`RuntimeErrorCode::EventLogInvalid`]. Build custom limits with
/// [`EventLogLimits::new`] for tests or hosts that need tighter bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventLogLimits {
    value_limits: ValueLimits,
    max_entries_per_stream: usize,
    max_streams_per_instance: usize,
    max_read_entries: usize,
    max_stored_entries: usize,
}

impl EventLogLimits {
    /// Default maximum number of durable entries stored per event stream.
    pub const DEFAULT_MAX_ENTRIES_PER_STREAM: usize = DEFAULT_MAX_ENTRIES_PER_STREAM;

    /// Default maximum number of event streams stored per app instance.
    pub const DEFAULT_MAX_STREAMS_PER_INSTANCE: usize = DEFAULT_MAX_STREAMS_PER_INSTANCE;

    /// Default maximum number of entries returned by one bounded read.
    pub const DEFAULT_MAX_READ_ENTRIES: usize = DEFAULT_MAX_READ_ENTRIES;

    /// Default maximum number of durable entries stored across the whole log.
    pub const DEFAULT_MAX_STORED_ENTRIES: usize = DEFAULT_MAX_STORED_ENTRIES;

    /// Creates explicit event log limits.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when any capacity or
    /// value limit is zero.
    pub fn new(
        value_limits: ValueLimits,
        max_entries_per_stream: usize,
        max_streams_per_instance: usize,
        max_read_entries: usize,
        max_stored_entries: usize,
    ) -> Result<Self, RuntimeError> {
        let limits = Self {
            value_limits,
            max_entries_per_stream,
            max_streams_per_instance,
            max_read_entries,
            max_stored_entries,
        };
        limits.validate()?;
        Ok(limits)
    }

    /// Validates that every configured bound is enforceable.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when a capacity or value
    /// limit is zero.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.max_entries_per_stream == 0
            || self.max_streams_per_instance == 0
            || self.max_read_entries == 0
            || self.max_stored_entries == 0
        {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "event log entry, stream, read and stored entry limits must all be greater than zero",
            ));
        }
        self.value_limits.validate().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        Ok(())
    }

    /// Returns the payload value limits checked on every entry.
    pub fn value_limits(&self) -> &ValueLimits {
        &self.value_limits
    }

    /// Returns the maximum number of entries one stream may store.
    pub const fn max_entries_per_stream(&self) -> usize {
        self.max_entries_per_stream
    }

    /// Returns the maximum number of streams one app instance may own.
    pub const fn max_streams_per_instance(&self) -> usize {
        self.max_streams_per_instance
    }

    /// Returns the maximum number of entries one bounded read may return.
    pub const fn max_read_entries(&self) -> usize {
        self.max_read_entries
    }

    /// Returns the maximum total number of entries the whole log may store.
    pub const fn max_stored_entries(&self) -> usize {
        self.max_stored_entries
    }
}

impl Default for EventLogLimits {
    fn default() -> Self {
        Self {
            value_limits: ValueLimits::default(),
            max_entries_per_stream: DEFAULT_MAX_ENTRIES_PER_STREAM,
            max_streams_per_instance: DEFAULT_MAX_STREAMS_PER_INSTANCE,
            max_read_entries: DEFAULT_MAX_READ_ENTRIES,
            max_stored_entries: DEFAULT_MAX_STORED_ENTRIES,
        }
    }
}

/// Metadata for one durable event stream.
///
/// A metadata value exists only for a stream that has at least one durable
/// entry; absence is reported as `None` by the service queries rather than as
/// zero. `latest_sequence` and `latest_event_id` stay [`Option`] so a missing
/// position and a measured zero are never confused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventLogStreamMetadata {
    instance_id: AppInstanceId,
    stream_id: EventStreamId,
    entry_count: usize,
    latest_sequence: Option<EventSequence>,
    latest_event_id: Option<LogEventId>,
}

impl EventLogStreamMetadata {
    /// Returns the app instance that owns the stream.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the stream identity.
    pub fn stream_id(&self) -> &EventStreamId {
        &self.stream_id
    }

    /// Returns the number of stored entries in the stream.
    pub const fn entry_count(&self) -> usize {
        self.entry_count
    }

    /// Returns the latest stored sequence, or `None` for an absent stream.
    pub const fn latest_sequence(&self) -> Option<EventSequence> {
        self.latest_sequence
    }

    /// Returns the latest stored event identity, or `None` for an absent
    /// stream.
    pub const fn latest_event_id(&self) -> Option<LogEventId> {
        self.latest_event_id
    }
}

/// Durable `eventlog/v1` runtime service over a replaceable storage boundary.
///
/// The service owns validation, atomic per-stream sequence assignment, global
/// event identity allocation, quotas, in-memory read indexes and recovery
/// validation. Storage persistence is delegated to an injected
/// [`EventLogStore`]; [`EventLogService::open_file`] configures the built-in
/// append-only file store, [`EventLogService::open`] accepts any store and
/// [`EventLogService::in_memory`] configures a volatile store for ephemeral
/// runtimes and tests. Appends and reads use one mutex, never hold it across an
/// await and never execute Lua or provider code.
pub struct EventLogService {
    store: Arc<dyn EventLogStore>,
    limits: EventLogLimits,
    state: Mutex<EventLogState>,
}

struct EventLogState {
    instances: BTreeMap<AppInstanceId, InstanceLog>,
    total_entries: usize,
    next_event_id: Option<u64>,
}

#[derive(Default)]
struct InstanceLog {
    streams: BTreeMap<EventStreamId, Vec<EventLogEntry>>,
}

impl EventLogState {
    fn empty() -> Self {
        Self {
            instances: BTreeMap::new(),
            total_entries: 0,
            next_event_id: Some(1),
        }
    }
}

impl EventLogService {
    /// Creates a volatile in-memory event log service with default limits.
    ///
    /// The default limits are non-zero constants, so constructing an empty
    /// in-memory service cannot fail. Durable hosts configure
    /// [`EventLogService::open_file`] or [`EventLogService::open`] instead.
    pub fn in_memory() -> Self {
        Self {
            store: Arc::new(MemoryEventLogStore::new()),
            limits: EventLogLimits::default(),
            state: Mutex::new(EventLogState::empty()),
        }
    }

    /// Creates an empty volatile in-memory event log service with explicit
    /// limits.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when any limit is zero.
    pub fn in_memory_with_limits(limits: EventLogLimits) -> Result<Self, RuntimeError> {
        limits.validate()?;
        Ok(Self {
            store: Arc::new(MemoryEventLogStore::new()),
            limits,
            state: Mutex::new(EventLogState::empty()),
        })
    }

    /// Opens a durable event log service over an injected storage boundary.
    ///
    /// Existing records are loaded with the stored-entry quota, validated
    /// fail-closed and indexed before the service is returned. Recovery
    /// rejects malformed entries, unsupported versions, duplicate or
    /// non-contiguous stream sequences, duplicate or non-monotonic event
    /// identities and quota violations.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] for invalid limits and
    /// the structured storage, validation or quota error of the store or
    /// recovered records.
    pub fn open(
        store: Arc<dyn EventLogStore>,
        limits: EventLogLimits,
    ) -> Result<Self, RuntimeError> {
        limits.validate()?;
        let max_stored = limits.max_stored_entries;
        let records = store.load_entries(max_stored)?;
        if records.len() > max_stored {
            return Err(event_log_full(format!(
                "loaded event log has {} entries, exceeding the {max_stored} entry capacity limit",
                records.len()
            )));
        }
        let state = recover_state(records, &limits)?;
        Ok(Self {
            store,
            limits,
            state: Mutex::new(state),
        })
    }

    /// Opens or creates a file-backed durable event log service under `root`.
    ///
    /// The root directory contains one documented append-only log file
    /// (`eventlog.v1.jsonl`). The codec uses the service value limits so
    /// recovery and append validation agree.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] for invalid limits and
    /// [`RuntimeErrorCode::EventLogUnavailable`] when the root or log file
    /// cannot be created or read, plus any recovery validation error.
    pub fn open_file(
        root: impl Into<PathBuf>,
        limits: EventLogLimits,
    ) -> Result<Self, RuntimeError> {
        limits.validate()?;
        let store = FileEventLogStore::open_with_value_limits(root, limits.value_limits)?;
        Self::open(Arc::new(store), limits)
    }

    /// Returns the configured limits of this service.
    pub fn limits(&self) -> &EventLogLimits {
        &self.limits
    }

    /// Validates and appends one semantic event to a stream.
    ///
    /// The service validates the event kind, labels and bounded payload
    /// fail-closed, allocates the next per-stream [`EventSequence`] and next
    /// global [`LogEventId`] under the service lock, persists the complete
    /// entry through the store and only then publishes it in memory. A
    /// rejected append consumes no sequence or identity.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::EventLogInvalid`] for invalid labels or
    /// payloads, [`RuntimeErrorCode::EventLogFull`] when a stream, instance,
    /// global or sequence-space quota is exhausted and the store's structured
    /// error when persistence fails.
    pub fn append(
        &self,
        instance: &AppInstanceId,
        stream: &EventStreamId,
        kind: EventLogKind,
    ) -> Result<EventLogEntry, RuntimeError> {
        validate_label("app instance id", instance.as_str(), MAX_INSTANCE_ID_BYTES)
            .map_err(|error| event_log_invalid(error.message()))?;
        validate_kind(&kind, &self.limits.value_limits)?;
        let mut state = lock(&self.state);
        let (next_sequence, stream_exists, stream_count, instance_stream_count) = {
            let instance_log = state.instances.get(instance);
            let existing_entries = instance_log.and_then(|log| log.streams.get(stream));
            let next_sequence = match existing_entries.and_then(|entries| entries.last()) {
                Some(last) => match last.sequence().next() {
                    Some(next) => next,
                    None => {
                        return Err(event_log_full(format!(
                            "event stream `{stream}` of app instance `{instance}` exhausted the event sequence space"
                        )));
                    }
                },
                None => EventSequence::FIRST,
            };
            (
                next_sequence,
                existing_entries.is_some(),
                existing_entries.map_or(0, Vec::len),
                instance_log.map_or(0, |log| log.streams.len()),
            )
        };
        if stream_exists {
            if stream_count >= self.limits.max_entries_per_stream {
                return Err(event_log_full(format!(
                    "event stream `{stream}` of app instance `{instance}` reached the {} entry quota",
                    self.limits.max_entries_per_stream
                )));
            }
        } else if instance_stream_count >= self.limits.max_streams_per_instance {
            return Err(event_log_full(format!(
                "app instance `{instance}` reached the {} stream quota",
                self.limits.max_streams_per_instance
            )));
        }
        if state.total_entries >= self.limits.max_stored_entries {
            return Err(event_log_full(format!(
                "the event log reached the {} stored entry quota",
                self.limits.max_stored_entries
            )));
        }
        let next_event_id = state
            .next_event_id
            .ok_or_else(|| event_log_full("the event log exhausted the event identity space"))?;
        let event_id = match LogEventId::new(next_event_id) {
            Some(event_id) => event_id,
            None => {
                return Err(event_log_full(
                    "the event log exhausted the event identity space",
                ));
            }
        };
        let entry = EventLogEntry::new(
            event_id,
            instance.clone(),
            stream.clone(),
            next_sequence,
            kind,
        );
        self.store.append_entry(&entry)?;
        {
            let instance_log = state.instances.entry(instance.clone()).or_default();
            instance_log
                .streams
                .entry(stream.clone())
                .or_default()
                .push(entry.clone());
        }
        state.total_entries += 1;
        state.next_event_id = next_event_id.checked_add(1);
        Ok(entry)
    }

    /// Reads one bounded page of entries strictly after `after` from a stream.
    ///
    /// Entries are returned in ascending sequence order. A missing stream
    /// returns an empty vector; an `after` sequence at or beyond the latest
    /// sequence also returns an empty vector. `limit` must be between one and
    /// [`EventLogLimits::max_read_entries`] inclusive.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `limit` is zero or
    /// exceeds the configured maximum read size.
    pub fn read_events(
        &self,
        instance: &AppInstanceId,
        stream: &EventStreamId,
        after: Option<EventSequence>,
        limit: usize,
    ) -> Result<Vec<EventLogEntry>, RuntimeError> {
        if limit == 0 || limit > self.limits.max_read_entries {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                format!(
                    "event log read limit must be between 1 and {} entries",
                    self.limits.max_read_entries
                ),
            ));
        }
        let state = lock(&self.state);
        let Some(entries) = state
            .instances
            .get(instance)
            .and_then(|log| log.streams.get(stream))
        else {
            return Ok(Vec::new());
        };
        let start = match after {
            None => 0,
            Some(after) => entries.partition_point(|entry| entry.sequence() <= after),
        };
        let end = start.saturating_add(limit).min(entries.len());
        Ok(entries[start..end].to_vec())
    }

    /// Returns the latest stored sequence of a stream, or `None` when the
    /// stream has no durable entries.
    pub fn latest_sequence(
        &self,
        instance: &AppInstanceId,
        stream: &EventStreamId,
    ) -> Option<EventSequence> {
        let state = lock(&self.state);
        state
            .instances
            .get(instance)
            .and_then(|log| log.streams.get(stream))
            .and_then(|entries| entries.last())
            .map(|entry| entry.sequence())
    }

    /// Returns metadata for one stored stream, or `None` when it has no
    /// durable entries.
    pub fn stream_metadata(
        &self,
        instance: &AppInstanceId,
        stream: &EventStreamId,
    ) -> Option<EventLogStreamMetadata> {
        let state = lock(&self.state);
        let entries = state
            .instances
            .get(instance)
            .and_then(|log| log.streams.get(stream))?;
        Some(metadata_for(instance, stream, entries))
    }

    /// Lists metadata for every stored stream of one app instance in stream
    /// identity order.
    ///
    /// The result is bounded by [`EventLogLimits::max_streams_per_instance`].
    /// An instance with no stored streams returns an empty vector.
    pub fn list_streams(&self, instance: &AppInstanceId) -> Vec<EventLogStreamMetadata> {
        let state = lock(&self.state);
        let Some(instance_log) = state.instances.get(instance) else {
            return Vec::new();
        };
        instance_log
            .streams
            .iter()
            .map(|(stream, entries)| metadata_for(instance, stream, entries))
            .collect()
    }
}

fn recover_state(
    records: Vec<EventLogEntry>,
    limits: &EventLogLimits,
) -> Result<EventLogState, RuntimeError> {
    let mut state = EventLogState::empty();
    let mut last_event_id: Option<LogEventId> = None;
    for entry in records {
        validate_entry(&entry, &limits.value_limits)?;
        if let Some(previous) = last_event_id {
            if entry.event_id() <= previous {
                return Err(event_log_invalid(format!(
                    "event id {} is not strictly after previous event id {}; duplicate or out-of-order event ids are rejected",
                    entry.event_id().value(),
                    previous.value()
                )));
            }
        }
        last_event_id = Some(entry.event_id());
        if state.total_entries >= limits.max_stored_entries {
            return Err(event_log_full(format!(
                "the stored event log exceeds the {} entry capacity limit",
                limits.max_stored_entries
            )));
        }
        let instance = entry.instance_id().clone();
        let stream = entry.stream_id().clone();
        {
            let instance_log = state.instances.entry(instance.clone()).or_default();
            let stream_exists = instance_log.streams.contains_key(&stream);
            if !stream_exists && instance_log.streams.len() >= limits.max_streams_per_instance {
                return Err(event_log_full(format!(
                    "app instance `{instance}` exceeds the {} stream capacity limit",
                    limits.max_streams_per_instance
                )));
            }
            let expected = match instance_log
                .streams
                .get(&stream)
                .and_then(|entries| entries.last())
            {
                Some(last) => match last.sequence().next() {
                    Some(next) => next,
                    None => {
                        return Err(event_log_invalid(format!(
                            "event stream `{stream}` of app instance `{instance}` continues past the maximum event sequence"
                        )));
                    }
                },
                None => EventSequence::FIRST,
            };
            if entry.sequence() != expected {
                return Err(event_log_invalid(format!(
                    "event stream `{stream}` of app instance `{instance}` expected sequence {expected} but found {}; gaps, duplicate and out-of-order sequences are rejected",
                    entry.sequence()
                )));
            }
            let entries_len = instance_log.streams.get(&stream).map_or(0, Vec::len);
            if entries_len >= limits.max_entries_per_stream {
                return Err(event_log_full(format!(
                    "event stream `{stream}` of app instance `{instance}` exceeds the {} entry capacity limit",
                    limits.max_entries_per_stream
                )));
            }
            instance_log.streams.entry(stream).or_default().push(entry);
        }
        state.total_entries += 1;
    }
    state.next_event_id = match last_event_id {
        Some(id) => id.value().checked_add(1),
        None => Some(1),
    };
    Ok(state)
}

fn metadata_for(
    instance: &AppInstanceId,
    stream: &EventStreamId,
    entries: &[EventLogEntry],
) -> EventLogStreamMetadata {
    let latest = entries.last();
    EventLogStreamMetadata {
        instance_id: instance.clone(),
        stream_id: stream.clone(),
        entry_count: entries.len(),
        latest_sequence: latest.map(|entry| entry.sequence()),
        latest_event_id: latest.map(|entry| entry.event_id()),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn event_log_invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::EventLogInvalid, message)
}

fn event_log_full(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::EventLogFull, message)
}
