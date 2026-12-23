//! Versioned projection snapshot, update and reconnect contracts
//! (`projection/v1`) and the generic projection engine.

use std::fmt;

use freya_lua_host::HostValue;

use crate::identity::AppInstanceId;

use super::event::{EventLogKindTag, EventLogRef};
use super::identity::{
    EventSequence, EventStreamId, LogEventId, ProjectionCheckpoint, ProjectionCursor, ProjectionId,
    ProjectionRevision,
};
use super::protocol::ProjectionVersion;

mod engine;

pub use engine::{
    ProjectionApplyOutcome, ProjectionEngine, ProjectionLimits, ProjectionReconnectResponse,
    ProjectionReducer, ProjectionSpec,
};

#[cfg(test)]
mod tests;

/// An owned, read-only snapshot of one derived projection.
///
/// A snapshot carries the `projection/v1` version, the app-defined
/// [`ProjectionId`], the owning [`AppInstanceId`], the durable
/// [`ProjectionCheckpoint`] (stream cursor and revision) and the bounded
/// [`HostValue`] projection state whose schema belongs to the app or plugin
/// reducer. It never exposes a runtime context, Lua state, capability object,
/// presentation element or window handle.
///
/// Revisions are owned by the generic projection engine: a snapshot starts at
/// [`ProjectionRevision::INITIAL`] before any durable entry is applied and
/// every applied `Next` update, rebuild or checkpoint restore publishes a
/// snapshot with a fresh monotonic revision. A later commit never mutates an
/// earlier owned snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectionSnapshot {
    version: ProjectionVersion,
    projection_id: ProjectionId,
    instance_id: AppInstanceId,
    checkpoint: ProjectionCheckpoint,
    state: HostValue,
}

impl ProjectionSnapshot {
    /// Creates a version 1 projection snapshot at one checkpoint.
    pub fn new(
        projection_id: ProjectionId,
        instance_id: AppInstanceId,
        checkpoint: ProjectionCheckpoint,
        state: HostValue,
    ) -> Self {
        Self {
            version: ProjectionVersion::CURRENT,
            projection_id,
            instance_id,
            checkpoint,
            state,
        }
    }

    /// Returns the projection schema version carried by the snapshot.
    pub const fn version(&self) -> ProjectionVersion {
        self.version
    }

    /// Returns the app-defined projection identity.
    pub fn projection_id(&self) -> &ProjectionId {
        &self.projection_id
    }

    /// Returns the app instance that owns the projection.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the durable stream cursor and snapshot revision checkpoint.
    pub fn checkpoint(&self) -> &ProjectionCheckpoint {
        &self.checkpoint
    }

    /// Returns the applied event stream cursor.
    pub fn cursor(&self) -> &ProjectionCursor {
        self.checkpoint.cursor()
    }

    /// Returns the monotonic projection snapshot revision.
    pub const fn revision(&self) -> ProjectionRevision {
        self.checkpoint.revision()
    }

    /// Returns the bounded app-defined projection state.
    pub fn state(&self) -> &HostValue {
        &self.state
    }

    /// Consumes the snapshot and returns its bounded projection state.
    pub fn into_state(self) -> HostValue {
        self.state
    }
}

/// One ordered live projection update envelope.
///
/// An update carries the `projection/v1` version, the app-defined
/// [`ProjectionId`], a reference to the source durable [`EventLogRef`]
/// (sequence, event id, stream, instance and semantic kind tag) and the bounded
/// app-defined delta payload. Subscribers order and deduplicate updates by the
/// referenced event sequence and apply
/// [`ProjectionUpdateOrder::Next`](crate::durable::ProjectionUpdateOrder::Next)
/// updates only; the delta payload schema belongs to the app or plugin
/// projection reducer and the runtime never interprets it.
///
/// Applying a `Next` update advances the projection cursor to the update's
/// sequence and the snapshot revision by one. A `Duplicate` or `Stale` update
/// changes nothing; a `Gap` update is never applied and triggers a rebuild from
/// the durable event log.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectionUpdate {
    version: ProjectionVersion,
    projection_id: ProjectionId,
    event: EventLogRef,
    delta: HostValue,
}

impl ProjectionUpdate {
    /// Creates a version 1 update for one source durable event and bounded
    /// app-defined delta.
    pub fn new(projection_id: ProjectionId, event: EventLogRef, delta: HostValue) -> Self {
        Self {
            version: ProjectionVersion::CURRENT,
            projection_id,
            event,
            delta,
        }
    }

    /// Returns the projection schema version carried by the update.
    pub const fn version(&self) -> ProjectionVersion {
        self.version
    }

    /// Returns the app-defined projection identity.
    pub fn projection_id(&self) -> &ProjectionId {
        &self.projection_id
    }

    /// Returns the reference to the durable event that produced this update.
    pub fn event(&self) -> &EventLogRef {
        &self.event
    }

    /// Returns the app instance that owns the source event.
    pub fn instance_id(&self) -> &AppInstanceId {
        self.event.instance_id()
    }

    /// Returns the event stream the source event belongs to.
    pub fn stream_id(&self) -> &EventStreamId {
        self.event.stream_id()
    }

    /// Returns the per-stream ordering sequence of the source event.
    pub const fn sequence(&self) -> EventSequence {
        self.event.sequence()
    }

    /// Returns the stable identity of the source event.
    pub const fn event_id(&self) -> LogEventId {
        self.event.event_id()
    }

    /// Returns the semantic kind tag of the source event.
    pub const fn kind(&self) -> EventLogKindTag {
        self.event.kind()
    }

    /// Returns the bounded app-defined projection delta payload.
    pub fn delta(&self) -> &HostValue {
        &self.delta
    }

    /// Consumes the update and returns its bounded delta payload.
    pub fn into_delta(self) -> HostValue {
        self.delta
    }
}

/// Reconnect handshake request for one derived projection.
///
/// A subscriber that reconnects sends its last known [`ProjectionCheckpoint`]
/// together with the app-defined projection identity and app instance. The
/// checkpoint cursor exposes [`ProjectionReconnectRequest::since_sequence`],
/// the first durable sequence still needed inclusive (or `None` when the
/// cursor already reached the maximum sequence), and the checkpoint exposes
/// [`ProjectionReconnectRequest::revision`], the last projection snapshot
/// revision the subscriber holds.
///
/// The generic projection engine answers with a
/// [`ProjectionReconnectOutcome`]: `Resume` only when its live update history
/// can continue contiguously from `since_sequence` at `revision`; otherwise
/// `RebuildFromLog`, which rebuilds a fresh snapshot from the durable event log
/// in per-stream sequence order (from a retained checkpoint cursor on restore,
/// or from [`EventSequence::FIRST`] on a full rebuild) and publishes it with a
/// new revision before live updates resume. An empty cursor starts at
/// [`EventSequence::FIRST`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectionReconnectRequest {
    version: ProjectionVersion,
    projection_id: ProjectionId,
    instance_id: AppInstanceId,
    checkpoint: ProjectionCheckpoint,
}

impl ProjectionReconnectRequest {
    /// Creates a version 1 reconnect request for one known checkpoint.
    pub fn new(
        projection_id: ProjectionId,
        instance_id: AppInstanceId,
        checkpoint: ProjectionCheckpoint,
    ) -> Self {
        Self {
            version: ProjectionVersion::CURRENT,
            projection_id,
            instance_id,
            checkpoint,
        }
    }

    /// Returns the projection schema version carried by the request.
    pub const fn version(&self) -> ProjectionVersion {
        self.version
    }

    /// Returns the app-defined projection identity.
    pub fn projection_id(&self) -> &ProjectionId {
        &self.projection_id
    }

    /// Returns the app instance that owns the projection.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the last known projection checkpoint.
    pub fn checkpoint(&self) -> &ProjectionCheckpoint {
        &self.checkpoint
    }

    /// Returns the applied event stream cursor held by the subscriber.
    pub fn cursor(&self) -> &ProjectionCursor {
        self.checkpoint.cursor()
    }

    /// Returns the event stream the projection applies to.
    pub fn stream_id(&self) -> &EventStreamId {
        self.checkpoint.stream_id()
    }

    /// Returns the first durable sequence the subscriber still needs,
    /// inclusive, or `None` when the cursor reached the maximum sequence.
    pub fn since_sequence(&self) -> Option<EventSequence> {
        self.checkpoint.since_sequence()
    }

    /// Returns the last projection snapshot revision the subscriber holds.
    pub const fn revision(&self) -> ProjectionRevision {
        self.checkpoint.revision()
    }
}

/// Outcome of one projection reconnect handshake.
///
/// The generic projection engine chooses the outcome from its retained live
/// update history and current projection revision; the vocabulary is part of
/// the `projection/v1` contract so a consumer can distinguish continuing live
/// updates from a required rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProjectionReconnectOutcome {
    /// Ordered live updates continue from the request's `since_sequence` at
    /// its revision; apply them with cursor ordering rules.
    Resume,
    /// The live history or revision cannot serve the checkpoint; rebuild the
    /// projection from the durable event log and publish a fresh snapshot.
    RebuildFromLog,
}

impl ProjectionReconnectOutcome {
    /// Returns the stable lowercase outcome spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::RebuildFromLog => "rebuild_from_log",
        }
    }
}

impl fmt::Display for ProjectionReconnectOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
