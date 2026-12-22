//! Generic `projection/v1` engine: deterministic rebuild from the durable
//! event log, ordered live delta application and reconnect coordination.
//!
//! [`ProjectionEngine`] binds one app-defined projection to one app instance
//! event stream of an [`EventLogService`]. The app or plugin layer supplies a
//! [`ProjectionReducer`] and a [`ProjectionSpec`] naming the projection and
//! the core semantic kinds it folds; the engine owns the cursor, revision,
//! bounded live update history, rebuild and reconnect decisions. The engine
//! carries no chat, conversation, persona, agent-loop, UI or Lua semantics.
//!
//! # Ordering and rebuild rules
//!
//! - Rebuilds read durable entries in bounded pages with the configured
//!   [`ProjectionLimits`] read size (clamped to the event log read limit) and
//!   fold accepted entries in ascending per-stream [`EventSequence`] order,
//!   starting from [`EventSequence::FIRST`] for an empty rebuild or strictly
//!   after the checkpoint cursor for [`ProjectionEngine::restore`]. Entries
//!   whose kind the projection spec does not accept are skipped for folding
//!   while the cursor still advances over them, so a filtered projection's
//!   cursor always names the last durable sequence in its stream.
//! - A successful rebuild or checkpoint restore publishes one owned
//!   [`ProjectionSnapshot`] with a fresh monotonic revision and clears the
//!   incremental update history, because earlier live deltas belong to the
//!   previous revision lineage.
//! - [`ProjectionEngine::apply_update`] applies only `next` sequence updates.
//!   Applying one verifies the source durable event identity and kind, applies
//!   the bounded delta through the reducer (or advances without changing state
//!   when the kind is not accepted), advances the cursor and revision by one
//!   and retains the update in the bounded reconnect history. `duplicate` and
//!   `stale` updates are ignored without changing state, cursor or revision.
//!   A `gap` update is never applied and returns
//!   [`RuntimeErrorCode::ProjectionRequiresRebuild`](crate::RuntimeErrorCode::ProjectionRequiresRebuild);
//!   the caller rebuilds from the durable event log to restore a complete
//!   snapshot.
//! - [`ProjectionEngine::reconnect`] answers `resume` only when the retained
//!   history still holds every delta from the subscriber's `since_sequence`
//!   through the current cursor at exactly the subscriber's checkpoint
//!   revision. Otherwise it rebuilds from the durable event log, publishes a
//!   fresh snapshot and returns it with the `rebuild_from_log` outcome.
//! - The durable event log is the source of truth. The engine only reads it;
//!   it never appends, rewrites or truncates durable entries, and projection
//!   state is always recomputable by a full rebuild.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{HostValue, ValueLimits};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;

use super::super::event::{validate_payload, EventLogEntry, EventLogKindTag};
use super::super::identity::{
    EventSequence, EventStreamId, ProjectionCheckpoint, ProjectionCursor, ProjectionId,
    ProjectionRevision, ProjectionUpdateOrder,
};
use super::super::protocol::ProjectionVersion;
use super::super::service::EventLogService;
use super::{
    ProjectionReconnectOutcome, ProjectionReconnectRequest, ProjectionSnapshot, ProjectionUpdate,
};

/// Default maximum number of durable entries one rebuild page reads.
const DEFAULT_MAX_READ_ENTRIES: usize = 64;

/// Default maximum number of live updates retained for reconnect resume.
const DEFAULT_MAX_UPDATE_HISTORY: usize = 128;

/// Identity, version and accepted core semantic kinds of one projection.
///
/// A spec is owned plain data. It names the projection through a validated
/// [`ProjectionId`], carries the current [`ProjectionVersion`] and declares
/// which closed core [`EventLogKindTag`] values the projection folds. Durable
/// entries of other kinds are skipped by the engine while the stream cursor
/// still advances over them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectionSpec {
    id: ProjectionId,
    version: ProjectionVersion,
    accepted_kinds: Vec<EventLogKindTag>,
}

impl ProjectionSpec {
    /// Creates a version 1 projection spec for one projection identity and
    /// accepted core event kinds.
    ///
    /// Accepted kinds are stored in ascending tag order so membership checks
    /// and iteration are deterministic. An empty accepted list is allowed and
    /// means the projection folds no durable kind, leaving its initial state
    /// while its cursor tracks the stream.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `accepted_kinds`
    /// lists the same kind more than once.
    pub fn new(
        id: ProjectionId,
        accepted_kinds: impl IntoIterator<Item = EventLogKindTag>,
    ) -> Result<Self, RuntimeError> {
        let mut kinds = Vec::new();
        for kind in accepted_kinds {
            if kinds.contains(&kind) {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    format!("projection `{id}` lists event kind `{kind}` more than once"),
                ));
            }
            kinds.push(kind);
        }
        kinds.sort();
        Ok(Self {
            id,
            version: ProjectionVersion::CURRENT,
            accepted_kinds: kinds,
        })
    }

    /// Creates a version 1 projection spec that accepts every closed core
    /// semantic kind.
    pub fn all_kinds(id: ProjectionId) -> Self {
        Self {
            id,
            version: ProjectionVersion::CURRENT,
            accepted_kinds: vec![
                EventLogKindTag::Message,
                EventLogKindTag::ToolCall,
                EventLogKindTag::ToolResult,
                EventLogKindTag::UserInput,
                EventLogKindTag::WorkflowTransition,
                EventLogKindTag::RunStatusChange,
            ],
        }
    }

    /// Returns the app-defined projection identity.
    pub fn id(&self) -> &ProjectionId {
        &self.id
    }

    /// Returns the `projection/v1` schema version of the spec.
    pub const fn version(&self) -> ProjectionVersion {
        self.version
    }

    /// Returns the accepted core semantic kinds in ascending tag order.
    pub fn accepted_kinds(&self) -> &[EventLogKindTag] {
        &self.accepted_kinds
    }

    /// Returns whether the projection folds durable entries of `kind`.
    pub fn accepts(&self, kind: EventLogKindTag) -> bool {
        self.accepted_kinds.binary_search(&kind).is_ok()
    }
}

/// Bounds enforced by a [`ProjectionEngine`] on values, reads and history.
///
/// All bounds are explicit and non-zero. `value_limits` validates the
/// projection's initial, folded and delta-applied [`HostValue`] state and every
/// incoming delta; `max_read_entries` bounds durable rebuild/read page sizes
/// (the engine additionally clamps to the event log service read limit);
/// `max_update_history` bounds how many recent live updates are retained for
/// reconnect resume. Exceeding a value limit rejects with
/// [`RuntimeErrorCode::ProjectionInvalid`]; history eviction only forces a
/// later reconnect to rebuild from the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectionLimits {
    value_limits: ValueLimits,
    max_read_entries: usize,
    max_update_history: usize,
}

impl ProjectionLimits {
    /// Default maximum number of durable entries read per rebuild page.
    pub const DEFAULT_MAX_READ_ENTRIES: usize = DEFAULT_MAX_READ_ENTRIES;

    /// Default maximum number of live updates retained for reconnect resume.
    pub const DEFAULT_MAX_UPDATE_HISTORY: usize = DEFAULT_MAX_UPDATE_HISTORY;

    /// Creates explicit projection limits.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when the read page size
    /// or update history bound is zero or any value limit is zero.
    pub fn new(
        value_limits: ValueLimits,
        max_read_entries: usize,
        max_update_history: usize,
    ) -> Result<Self, RuntimeError> {
        let limits = Self {
            value_limits,
            max_read_entries,
            max_update_history,
        };
        limits.validate()?;
        Ok(limits)
    }

    /// Validates that every configured bound is enforceable.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when any bound is zero.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.max_read_entries == 0 || self.max_update_history == 0 {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "projection read page and update history limits must both be greater than zero",
            ));
        }
        self.value_limits.validate().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        Ok(())
    }

    /// Returns the value limits checked on projection state and deltas.
    pub fn value_limits(&self) -> &ValueLimits {
        &self.value_limits
    }

    /// Returns the maximum number of durable entries one rebuild page reads.
    pub const fn max_read_entries(&self) -> usize {
        self.max_read_entries
    }

    /// Returns the maximum number of live updates retained for reconnect
    /// resume.
    pub const fn max_update_history(&self) -> usize {
        self.max_update_history
    }
}

impl Default for ProjectionLimits {
    fn default() -> Self {
        Self {
            value_limits: ValueLimits::default(),
            max_read_entries: DEFAULT_MAX_READ_ENTRIES,
            max_update_history: DEFAULT_MAX_UPDATE_HISTORY,
        }
    }
}

/// App- or plugin-supplied fold and delta reducer for one projection.
///
/// The runtime never interprets projection state or delta payloads. A reducer
/// must be deterministic and side-effect free so rebuilding from the durable
/// event log always produces the same state as applying the corresponding
/// ordered deltas. `fold_event` is called only for entries whose kind the
/// [`ProjectionSpec`] accepts, in ascending per-stream sequence order;
/// `apply_delta` receives `next` updates for accepted kinds after the engine
/// has verified the source durable event. Both return a replacement state and
/// leave the previous state untouched on error; the engine validates every
/// returned state and incoming delta against [`ProjectionLimits`].
pub trait ProjectionReducer: Send + Sync {
    /// Returns the bounded initial projection state before any durable entry is
    /// applied.
    fn initial_state(&self) -> HostValue;

    /// Folds one accepted durable event into `state` during a rebuild or
    /// checkpoint replay.
    ///
    /// # Errors
    ///
    /// Returns a structured [`RuntimeError`] when the event cannot be folded;
    /// the engine then leaves its published snapshot unchanged.
    fn fold_event(
        &self,
        state: &HostValue,
        entry: &EventLogEntry,
    ) -> Result<HostValue, RuntimeError>;

    /// Applies one ordered live delta update of an accepted kind to `state`.
    ///
    /// The update carries the verified durable source reference and the
    /// bounded app-defined delta. The returned state must equal what folding
    /// that durable event would produce.
    ///
    /// # Errors
    ///
    /// Returns a structured [`RuntimeError`] when the delta cannot be applied;
    /// the engine then leaves its snapshot, cursor and revision unchanged.
    fn apply_delta(
        &self,
        state: &HostValue,
        update: &ProjectionUpdate,
    ) -> Result<HostValue, RuntimeError>;
}

/// Result of applying one ordered live projection update.
///
/// `Applied` carries the new snapshot after a `next` update (including a next
/// update whose kind the projection spec does not accept, which advances the
/// cursor and revision without changing state). `Duplicate` and `Stale`
/// carry the unchanged snapshot. A `gap` update is never applied and is
/// reported as [`RuntimeErrorCode::ProjectionRequiresRebuild`].
#[derive(Clone, Debug, PartialEq)]
pub enum ProjectionApplyOutcome {
    /// The update was the exact next sequence and was committed.
    Applied(ProjectionSnapshot),
    /// The update repeated the last applied sequence and was ignored.
    Duplicate(ProjectionSnapshot),
    /// The update predated the cursor and was ignored without rewinding.
    Stale(ProjectionSnapshot),
}

impl ProjectionApplyOutcome {
    /// Returns the projection snapshot after handling the update.
    pub fn snapshot(&self) -> &ProjectionSnapshot {
        match self {
            Self::Applied(snapshot) | Self::Duplicate(snapshot) | Self::Stale(snapshot) => snapshot,
        }
    }

    /// Returns the sequence ordering classification handled for the update.
    pub const fn order(&self) -> ProjectionUpdateOrder {
        match self {
            Self::Applied(_) => ProjectionUpdateOrder::Next,
            Self::Duplicate(_) => ProjectionUpdateOrder::Duplicate,
            Self::Stale(_) => ProjectionUpdateOrder::Stale,
        }
    }
}

/// Answer to one [`ProjectionEngine::reconnect`] handshake.
///
/// On `resume`, `snapshot` is the engine's current snapshot and `updates` are
/// the retained ordered deltas strictly after the subscriber's checkpoint
/// cursor through that snapshot revision. On `rebuild_from_log`, the engine
/// rebuilds from the durable event log, `snapshot` is the freshly published
/// authoritative snapshot and `updates` is empty so the subscriber replaces
/// its state with the snapshot instead of applying deltas.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectionReconnectResponse {
    outcome: ProjectionReconnectOutcome,
    snapshot: ProjectionSnapshot,
    updates: Vec<ProjectionUpdate>,
}

impl ProjectionReconnectResponse {
    fn new(
        outcome: ProjectionReconnectOutcome,
        snapshot: ProjectionSnapshot,
        updates: Vec<ProjectionUpdate>,
    ) -> Self {
        Self {
            outcome,
            snapshot,
            updates,
        }
    }

    /// Returns whether the subscriber may resume ordered deltas or must adopt
    /// a freshly rebuilt snapshot.
    pub const fn outcome(&self) -> ProjectionReconnectOutcome {
        self.outcome
    }

    /// Returns the owned snapshot at the end of the handshake.
    pub fn snapshot(&self) -> &ProjectionSnapshot {
        &self.snapshot
    }

    /// Returns the ordered retained deltas since the subscriber cursor on
    /// `resume`, or an empty slice on `rebuild_from_log`.
    pub fn updates(&self) -> &[ProjectionUpdate] {
        &self.updates
    }
}

/// Generic `projection/v1` engine over one durable event stream.
///
/// The engine owns the derived [`ProjectionSnapshot`] for one
/// [`ProjectionSpec`] over one `(AppInstanceId, EventStreamId)` pair, a bounded
/// ring of recent ordered live updates for reconnect resume, and a reducer
/// supplied by the app or plugin layer. Every operation is synchronous,
/// acquires one short-lived mutex and never holds it across an await, runs Lua
/// or provider code, or writes the durable event log. Dropping the engine
/// discards only derived state; a later engine over the same durable log
/// rebuilds an equivalent snapshot.
pub struct ProjectionEngine {
    event_log: Arc<EventLogService>,
    spec: ProjectionSpec,
    instance_id: AppInstanceId,
    stream_id: EventStreamId,
    reducer: Arc<dyn ProjectionReducer>,
    limits: ProjectionLimits,
    state: Mutex<ProjectionEngineState>,
}

struct ProjectionEngineState {
    snapshot: ProjectionSnapshot,
    history: VecDeque<ProjectionUpdateRecord>,
}

struct ProjectionUpdateRecord {
    update: ProjectionUpdate,
    revision_before: ProjectionRevision,
    revision_after: ProjectionRevision,
}

impl ProjectionEngine {
    /// Opens a projection engine at the initial revision with empty state.
    ///
    /// The engine does not read the event log yet: its initial snapshot has
    /// cursor [`ProjectionCursor::start`] and revision
    /// [`ProjectionRevision::INITIAL`]. Call [`ProjectionEngine::rebuild`] to
    /// derive state from the durable log, [`ProjectionEngine::restore`] to
    /// replay from a retained snapshot checkpoint, or
    /// [`ProjectionEngine::apply_update`] to consume ordered live deltas.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] for invalid limits and
    /// [`RuntimeErrorCode::ProjectionInvalid`] when the initial state violates
    /// the configured value limits or the spec version is unsupported.
    pub fn new(
        event_log: Arc<EventLogService>,
        spec: ProjectionSpec,
        instance_id: AppInstanceId,
        stream_id: EventStreamId,
        reducer: Arc<dyn ProjectionReducer>,
        limits: ProjectionLimits,
    ) -> Result<Self, RuntimeError> {
        limits.validate()?;
        if spec.version() != ProjectionVersion::CURRENT {
            return Err(projection_invalid(format!(
                "unsupported projection schema version `{}`; expected `{}`",
                spec.version(),
                ProjectionVersion::CURRENT
            )));
        }
        let initial_state = reducer.initial_state();
        validate_projected_value("projection state", &initial_state, limits.value_limits())?;
        let snapshot = ProjectionSnapshot::new(
            spec.id().clone(),
            instance_id.clone(),
            ProjectionCheckpoint::new(
                ProjectionCursor::start(stream_id.clone()),
                ProjectionRevision::INITIAL,
            ),
            initial_state,
        );
        Ok(Self {
            event_log,
            spec,
            instance_id,
            stream_id,
            reducer,
            limits,
            state: Mutex::new(ProjectionEngineState {
                snapshot,
                history: VecDeque::new(),
            }),
        })
    }

    /// Returns the projection spec this engine folds.
    pub fn spec(&self) -> &ProjectionSpec {
        &self.spec
    }

    /// Returns the app instance whose durable stream this engine projects.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the durable event stream this engine projects.
    pub fn stream_id(&self) -> &EventStreamId {
        &self.stream_id
    }

    /// Returns the limits enforced by this engine.
    pub fn limits(&self) -> &ProjectionLimits {
        &self.limits
    }

    /// Returns a clone of the current owned projection snapshot.
    pub fn snapshot(&self) -> ProjectionSnapshot {
        lock(&self.state).snapshot.clone()
    }

    /// Rebuilds the projection from its initial state over the entire durable
    /// event stream and publishes a fresh snapshot revision.
    ///
    /// Entries are read in bounded pages and folded in ascending per-stream
    /// sequence order. Except for a non-contiguous durable stream, which
    /// rejects with [`RuntimeErrorCode::ProjectionRequiresRebuild`], a failed
    /// fold or value validation leaves the previous snapshot and reconnect
    /// history unchanged. A successful rebuild clears the incremental update
    /// history and advances the revision by one.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProjectionInvalid`] when the reducer
    /// returns invalid or oversized state or the revision space is exhausted,
    /// [`RuntimeErrorCode::ProjectionRequiresRebuild`] when the durable stream
    /// is not contiguous, and a store/service error from durable reads.
    pub fn rebuild(&self) -> Result<ProjectionSnapshot, RuntimeError> {
        let mut state = lock(&self.state);
        self.rebuild_locked(&mut state)
    }

    /// Restores a retained checkpoint snapshot and replays durable entries
    /// strictly after its cursor.
    ///
    /// The snapshot must belong to this engine's projection id, instance,
    /// stream and current schema version and carry bounded state. Replay reads
    /// durable entries in bounded pages and folds accepted entries after the
    /// checkpoint cursor; a cursor that points past the durable stream's latest
    /// sequence rejects with [`RuntimeErrorCode::ProjectionCursorInvalid`], so
    /// callers fall back to a full [`ProjectionEngine::rebuild`] instead of
    /// silently publishing partial state. A successful restore publishes a new
    /// snapshot whose revision is one past the greater of the engine's current
    /// revision and the checkpoint revision, and clears the incremental update
    /// history.
    ///
    /// The checkpoint state is trusted as retained derived state and the
    /// engine does not re-fold entries at or before the checkpoint cursor;
    /// callers that cannot prove the checkpoint came from this projection use
    /// [`ProjectionEngine::rebuild`] instead.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProjectionInvalid`] for a foreign
    /// projection, instance or schema version, invalid checkpoint state, a
    /// reducer failure or an exhausted revision space,
    /// [`RuntimeErrorCode::ProjectionCursorInvalid`] when the checkpoint cursor
    /// belongs to another stream or points past the durable stream, and
    /// [`RuntimeErrorCode::ProjectionRequiresRebuild`] when replay encounters a
    /// non-contiguous durable sequence.
    pub fn restore(
        &self,
        snapshot: &ProjectionSnapshot,
    ) -> Result<ProjectionSnapshot, RuntimeError> {
        if snapshot.version() != ProjectionVersion::CURRENT {
            return Err(projection_invalid(format!(
                "unsupported projection snapshot schema version `{}`; expected `{}`",
                snapshot.version(),
                ProjectionVersion::CURRENT
            )));
        }
        if snapshot.projection_id() != self.spec.id() {
            return Err(projection_invalid(format!(
                "checkpoint snapshot belongs to projection `{}` but this engine projects `{}`",
                snapshot.projection_id(),
                self.spec.id()
            )));
        }
        if snapshot.instance_id() != &self.instance_id {
            return Err(projection_invalid(format!(
                "checkpoint snapshot belongs to app instance `{}` but this engine projects `{}`",
                snapshot.instance_id(),
                self.instance_id
            )));
        }
        if snapshot.cursor().stream_id() != &self.stream_id {
            return Err(projection_cursor_invalid(format!(
                "checkpoint cursor `{}` does not belong to projection stream `{}`",
                snapshot.cursor(),
                self.stream_id
            )));
        }
        validate_projected_value(
            "projection state",
            snapshot.state(),
            self.limits.value_limits(),
        )?;

        let mut state = lock(&self.state);
        let latest = self
            .event_log
            .latest_sequence(&self.instance_id, &self.stream_id);
        if !cursor_within_latest(snapshot.cursor().last_sequence(), latest) {
            return Err(projection_cursor_invalid(format!(
                "checkpoint cursor `{}` points past durable stream `{}`; rebuild from the event log",
                snapshot.cursor(),
                self.stream_id
            )));
        }
        let (cursor, restored_state) =
            self.fold_from(snapshot.cursor().clone(), snapshot.state().clone())?;
        let base_revision = state.snapshot.revision().max(snapshot.revision());
        let next_revision = base_revision.next().ok_or_else(|| {
            projection_invalid("the projection revision space is exhausted; rebuild cannot publish")
        })?;
        let restored = ProjectionSnapshot::new(
            self.spec.id().clone(),
            self.instance_id.clone(),
            ProjectionCheckpoint::new(cursor, next_revision),
            restored_state,
        );
        state.snapshot = restored.clone();
        state.history.clear();
        Ok(restored)
    }

    /// Applies one ordered `projection/v1` live update envelope.
    ///
    /// The envelope must carry the current schema version, this projection's
    /// id and instance and this engine's stream. The engine classifies the
    /// update sequence against its cursor using
    /// [`ProjectionCursor::classify`]:
    ///
    /// - `next`: the update must reference the matching durable event (event
    ///   id and kind at that sequence); the bounded delta is applied through
    ///   the reducer for accepted kinds, or state is left unchanged for kinds
    ///   the projection spec does not accept. The cursor advances to the
    ///   sequence and the revision by one, and the update is retained in the
    ///   bounded reconnect history. A reducer, value or source-reference
    ///   failure leaves the snapshot and history unchanged.
    /// - `duplicate` or `stale`: ignored without changing state, cursor,
    ///   revision or history.
    /// - `gap`: never applied; returns
    ///   [`RuntimeErrorCode::ProjectionRequiresRebuild`] and leaves the
    ///   snapshot unchanged so the caller can rebuild from the durable log.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProjectionInvalid`] for a foreign
    /// projection/instance/stream/id/kind, a missing or mismatched durable
    /// source event, an oversized or non-finite delta/state, reducer failure
    /// or exhausted revision space; [`RuntimeErrorCode::ProjectionRequiresRebuild`]
    /// for a sequence gap; and the durable read error when the source check
    /// cannot read the event log.
    pub fn apply_update(
        &self,
        update: &ProjectionUpdate,
    ) -> Result<ProjectionApplyOutcome, RuntimeError> {
        validate_update_envelope(update, &self.spec, &self.instance_id, &self.stream_id)?;
        let mut state = lock(&self.state);
        let current = state.snapshot.clone();
        let order = current.cursor().classify(update.sequence());
        match order {
            ProjectionUpdateOrder::Duplicate => {
                return Ok(ProjectionApplyOutcome::Duplicate(current));
            }
            ProjectionUpdateOrder::Stale => {
                return Ok(ProjectionApplyOutcome::Stale(current));
            }
            ProjectionUpdateOrder::Gap => {
                return Err(projection_requires_rebuild(format!(
                    "projection `{}` expected sequence {} on stream `{}` but received {}; rebuild from the durable event log",
                    self.spec.id(),
                    expected_sequence_text(current.cursor().since_sequence()),
                    self.stream_id,
                    update.sequence()
                )));
            }
            ProjectionUpdateOrder::Next => {}
        }
        self.verify_update_source(update)?;
        validate_projected_value(
            "projection delta",
            update.delta(),
            self.limits.value_limits(),
        )?;
        let next_state = if self.spec.accepts(update.kind()) {
            let next_state = self.reducer.apply_delta(current.state(), update)?;
            validate_projected_value("projection state", &next_state, self.limits.value_limits())?;
            next_state
        } else {
            current.state().clone()
        };
        let next_revision = current.revision().next().ok_or_else(|| {
            projection_invalid("the projection revision space is exhausted; update cannot commit")
        })?;
        let snapshot = ProjectionSnapshot::new(
            self.spec.id().clone(),
            self.instance_id.clone(),
            ProjectionCheckpoint::new(
                ProjectionCursor::after(self.stream_id.clone(), update.sequence()),
                next_revision,
            ),
            next_state,
        );
        state.snapshot = snapshot.clone();
        state.history.push_back(ProjectionUpdateRecord {
            update: update.clone(),
            revision_before: current.revision(),
            revision_after: next_revision,
        });
        while state.history.len() > self.limits.max_update_history() {
            state.history.pop_front();
        }
        Ok(ProjectionApplyOutcome::Applied(snapshot))
    }

    /// Answers one subscriber reconnect handshake from its checkpoint.
    ///
    /// The request must name this projection, instance and stream with the
    /// current schema version; a cursor stream mismatch or a cursor pointing
    /// past the durable stream rejects with
    /// [`RuntimeErrorCode::ProjectionCursorInvalid`]. The engine answers
    /// [`ProjectionReconnectOutcome::Resume`] only when the retained bounded
    /// update history contains every delta from the request's
    /// `since_sequence` through the current cursor at exactly the request's
    /// revision; the response then carries the current snapshot and those
    /// ordered deltas. A cursor already at the current cursor with the current
    /// revision resumes with no deltas. In every other case, including an
    /// expired or evicted cursor, a revision mismatch or an empty history, the
    /// engine rebuilds from the durable event log, clears the update history
    /// and returns [`ProjectionReconnectOutcome::RebuildFromLog`] with the
    /// fresh authoritative snapshot and no deltas.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::ProjectionInvalid`] for a foreign
    /// projection, instance or schema version,
    /// [`RuntimeErrorCode::ProjectionCursorInvalid`] for a foreign stream
    /// cursor or a cursor past the durable stream, and rebuild errors when the
    /// fallback rebuild fails.
    pub fn reconnect(
        &self,
        request: &ProjectionReconnectRequest,
    ) -> Result<ProjectionReconnectResponse, RuntimeError> {
        if request.version() != ProjectionVersion::CURRENT {
            return Err(projection_invalid(format!(
                "unsupported projection reconnect schema version `{}`; expected `{}`",
                request.version(),
                ProjectionVersion::CURRENT
            )));
        }
        if request.projection_id() != self.spec.id() {
            return Err(projection_invalid(format!(
                "reconnect request targets projection `{}` but this engine projects `{}`",
                request.projection_id(),
                self.spec.id()
            )));
        }
        if request.instance_id() != &self.instance_id {
            return Err(projection_invalid(format!(
                "reconnect request targets app instance `{}` but this engine projects `{}`",
                request.instance_id(),
                self.instance_id
            )));
        }
        if request.stream_id() != &self.stream_id {
            return Err(projection_cursor_invalid(format!(
                "reconnect cursor `{}` does not belong to projection stream `{}`",
                request.cursor(),
                self.stream_id
            )));
        }
        let mut state = lock(&self.state);
        let latest = self
            .event_log
            .latest_sequence(&self.instance_id, &self.stream_id);
        if !cursor_within_latest(request.cursor().last_sequence(), latest) {
            return Err(projection_cursor_invalid(format!(
                "reconnect cursor `{}` points past durable stream `{}`",
                request.cursor(),
                self.stream_id
            )));
        }
        if let Some(updates) = self.resume_updates(&state, request) {
            let snapshot = state.snapshot.clone();
            return Ok(ProjectionReconnectResponse::new(
                ProjectionReconnectOutcome::Resume,
                snapshot,
                updates,
            ));
        }
        let snapshot = self.rebuild_locked(&mut state)?;
        Ok(ProjectionReconnectResponse::new(
            ProjectionReconnectOutcome::RebuildFromLog,
            snapshot,
            Vec::new(),
        ))
    }

    fn rebuild_locked(
        &self,
        state: &mut ProjectionEngineState,
    ) -> Result<ProjectionSnapshot, RuntimeError> {
        let initial_state = self.reducer.initial_state();
        validate_projected_value(
            "projection state",
            &initial_state,
            self.limits.value_limits(),
        )?;
        let (cursor, rebuilt_state) = self.fold_from(
            ProjectionCursor::start(self.stream_id.clone()),
            initial_state,
        )?;
        let next_revision = state.snapshot.revision().next().ok_or_else(|| {
            projection_invalid("the projection revision space is exhausted; rebuild cannot publish")
        })?;
        let snapshot = ProjectionSnapshot::new(
            self.spec.id().clone(),
            self.instance_id.clone(),
            ProjectionCheckpoint::new(cursor, next_revision),
            rebuilt_state,
        );
        state.snapshot = snapshot.clone();
        state.history.clear();
        Ok(snapshot)
    }

    fn fold_from(
        &self,
        mut cursor: ProjectionCursor,
        mut state: HostValue,
    ) -> Result<(ProjectionCursor, HostValue), RuntimeError> {
        let page_size = self
            .limits
            .max_read_entries()
            .min(self.event_log.limits().max_read_entries());
        let mut after = cursor.last_sequence();
        loop {
            let page =
                self.event_log
                    .read_events(&self.instance_id, &self.stream_id, after, page_size)?;
            if page.is_empty() {
                break;
            }
            for entry in page {
                if cursor.classify(entry.sequence()) != ProjectionUpdateOrder::Next {
                    return Err(projection_requires_rebuild(format!(
                        "durable event stream `{}` of projection `{}` expected sequence {} but found {}; rebuild cannot fold a non-contiguous stream",
                        self.stream_id,
                        self.spec.id(),
                        expected_sequence_text(cursor.since_sequence()),
                        entry.sequence()
                    )));
                }
                if self.spec.accepts(entry.kind_tag()) {
                    state = self.reducer.fold_event(&state, &entry)?;
                    validate_projected_value(
                        "projection state",
                        &state,
                        self.limits.value_limits(),
                    )?;
                }
                cursor = ProjectionCursor::after(self.stream_id.clone(), entry.sequence());
                after = Some(entry.sequence());
            }
        }
        Ok((cursor, state))
    }

    fn verify_update_source(&self, update: &ProjectionUpdate) -> Result<(), RuntimeError> {
        let after = update
            .sequence()
            .get()
            .checked_sub(1)
            .and_then(EventSequence::new);
        let page = self
            .event_log
            .read_events(&self.instance_id, &self.stream_id, after, 1)?;
        let Some(entry) = page.first() else {
            return Err(projection_invalid(format!(
                "projection `{}` update sequence {} references no durable event on stream `{}`; append the durable fact before applying its delta",
                self.spec.id(),
                update.sequence(),
                self.stream_id
            )));
        };
        if entry.sequence() != update.sequence()
            || entry.event_id() != update.event_id()
            || entry.kind_tag() != update.kind()
        {
            return Err(projection_invalid(format!(
                "projection `{}` update sequence {} references event id {} kind `{}` but the durable event is event id {} kind `{}`",
                self.spec.id(),
                update.sequence(),
                update.event_id(),
                update.kind(),
                entry.event_id(),
                entry.kind_tag()
            )));
        }
        Ok(())
    }

    fn resume_updates(
        &self,
        state: &ProjectionEngineState,
        request: &ProjectionReconnectRequest,
    ) -> Option<Vec<ProjectionUpdate>> {
        let current = &state.snapshot;
        if request.revision() == current.revision()
            && request.cursor().last_sequence() == current.cursor().last_sequence()
        {
            return Some(Vec::new());
        }
        let since = request.since_sequence()?;
        let current_last = current.cursor().last_sequence()?;
        let start = state
            .history
            .iter()
            .position(|record| record.update.sequence() == since)?;
        let mut expected = Some(since);
        let mut previous_revision = request.revision();
        let mut updates = Vec::with_capacity(state.history.len() - start);
        for record in state.history.iter().skip(start) {
            if Some(record.update.sequence()) != expected {
                return None;
            }
            if record.revision_before != previous_revision {
                return None;
            }
            updates.push(record.update.clone());
            expected = record.update.sequence().next();
            previous_revision = record.revision_after;
        }
        if updates.last()?.sequence() != current_last {
            return None;
        }
        let last = state.history.back()?;
        if last.revision_after != current.revision() {
            return None;
        }
        Some(updates)
    }
}

impl fmt::Debug for ProjectionEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snapshot = self.snapshot();
        formatter
            .debug_struct("ProjectionEngine")
            .field("projection_id", self.spec.id())
            .field("instance_id", &self.instance_id)
            .field("stream_id", &self.stream_id)
            .field("checkpoint", snapshot.checkpoint())
            .finish()
    }
}

fn validate_update_envelope(
    update: &ProjectionUpdate,
    spec: &ProjectionSpec,
    instance_id: &AppInstanceId,
    stream_id: &EventStreamId,
) -> Result<(), RuntimeError> {
    if update.version() != ProjectionVersion::CURRENT {
        return Err(projection_invalid(format!(
            "unsupported projection update schema version `{}`; expected `{}`",
            update.version(),
            ProjectionVersion::CURRENT
        )));
    }
    if update.projection_id() != spec.id() {
        return Err(projection_invalid(format!(
            "projection update targets projection `{}` but this engine projects `{}`",
            update.projection_id(),
            spec.id()
        )));
    }
    if update.instance_id() != instance_id {
        return Err(projection_invalid(format!(
            "projection update targets app instance `{}` but this engine projects `{instance_id}`",
            update.instance_id()
        )));
    }
    if update.stream_id() != stream_id {
        return Err(projection_invalid(format!(
            "projection update targets stream `{}` but this engine projects `{stream_id}`",
            update.stream_id()
        )));
    }
    Ok(())
}

fn validate_projected_value(
    label: &str,
    value: &HostValue,
    limits: &ValueLimits,
) -> Result<(), RuntimeError> {
    validate_payload(label, value, limits).map_err(|error| {
        RuntimeError::new(
            RuntimeErrorCode::ProjectionInvalid,
            error.message().to_owned(),
        )
    })
}

fn cursor_within_latest(last: Option<EventSequence>, latest: Option<EventSequence>) -> bool {
    match (last, latest) {
        (None, _) => true,
        (Some(last), Some(latest)) => last <= latest,
        (Some(_), None) => false,
    }
}

fn expected_sequence_text(sequence: Option<EventSequence>) -> String {
    match sequence {
        Some(sequence) => sequence.to_string(),
        None => "none".to_owned(),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn projection_invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ProjectionInvalid, message)
}

fn projection_cursor_invalid(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ProjectionCursorInvalid, message)
}

fn projection_requires_rebuild(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ProjectionRequiresRebuild, message)
}
