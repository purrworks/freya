//! Versioned durable event log (`eventlog/v1`) runtime service, projection
//! (`projection/v1`) schema contracts and the generic projection engine.
//!
//! This module defines the owned, UI-independent data contracts for Freya's
//! durable state layer, implements the durable `eventlog/v1` runtime service
//! and implements the generic `projection/v1` engine over that service. It
//! contains no Rune, DOM, GPU, window or Lua state type and no chat, persona,
//! agent-loop or subagent semantics.
//!
//! The durable event log service ([`EventLogService`]) validates semantic
//! events, assigns per-stream [`EventSequence`] numbers and opaque
//! [`LogEventId`] identities atomically, enforces payload and storage quotas,
//! reads bounded cursor pages and recovers validated state through a
//! replaceable [`EventLogStore`] boundary. Serialization lives at the
//! [`EventLogCodec`] adapter boundary: [`EventLogJsonCodec`] is the closed
//! single-line JSON record codec and [`FileEventLogStore`] is the append-only
//! file-backed store under one root directory; [`MemoryEventLogStore`] is the
//! volatile test store. The generic projection engine ([`ProjectionEngine`])
//! folds a caller-supplied [`ProjectionReducer`] over bounded durable pages,
//! applies ordered live updates with deduplication and gap detection and
//! answers reconnect handshakes. Runtime persistence hooks record accepted
//! steer inputs, run status transitions, guarded tool call/result facts,
//! accepted job lifecycle transitions and committed package reload facts;
//! app-specific projection schemas and reducers remain later milestones.
//!
//! # Event log schema (`eventlog/v1`)
//!
//! An app instance owns zero or more independent event streams identified by
//! [`EventStreamId`] (for example a conversation, a workflow or a run). Each
//! durable fact is one immutable [`EventLogEntry`] carrying:
//!
//! - `EventLogVersion`, currently [`EventLogVersion::V1`] spelled `eventlog/v1`;
//! - a non-zero opaque [`LogEventId`] allocated once for the entry;
//! - the owning [`AppInstanceId`](crate::AppInstanceId) and its
//!   [`EventStreamId`];
//! - a per-stream non-zero [`EventSequence`];
//! - one closed core [`EventLogKind`].
//!
//! Ordering rules:
//!
//! - A stream's sequence starts at [`EventSequence::FIRST`] (`1`), strictly
//!   increases in append order, is never reused and has no meaning across
//!   streams. Zero is reserved and [`EventSequence::new`] rejects it; stepping
//!   past the sequence space returns `None` instead of wrapping.
//! - Consumers order and deduplicate durable entries by
//!   `(stream_id, sequence)`. A gap means durable facts are missing and must be
//!   reloaded from the log; it is different from a dropped transient run
//!   update.
//! - [`EventLogRef`] is the compact reference to one entry's identity, stream,
//!   sequence and kind tag used by projection updates.
//!
//! ## Semantic vocabulary and payloads
//!
//! [`EventLogKind`] is a closed core vocabulary of generic semantic facts:
//! `message`, `tool_call`, `tool_result`, `user_input`, `workflow_transition`
//! and `run_status_change`. It carries no chat persona, conversation-session,
//! agent-loop or subagent model: those belong to apps and Lua plugins.
//!
//! App-defined shape uses the bounded [`HostValue`](freya_lua_host::HostValue)
//! payload of an existing semantic kind (for example a message's role and
//! content, a tool's arguments or result, or a workflow transition detail).
//! The runtime never interprets a payload; its schema belongs to the app or
//! plugin that wrote it, and the runtime applies value limits at the Lua
//! boundary and when the [`EventLogService`] appends or recovers entries.
//!
//! Extension rules:
//!
//! - The core kind vocabulary is closed for `eventlog/v1`. An unknown kind or
//!   an unknown schema version is rejected fail-closed by a conforming runtime
//!   service; apps cannot invent arbitrary kind names.
//! - App-specific fields are added inside the bounded payload of a core kind
//!   under the owning app's schema rules.
//! - Adding a new core semantic fact is a schema change that requires a new
//!   documented event log version, never a chat-specific runtime field.
//! - Token deltas, output stream chunks, tool progress updates and transient
//!   [`RunEvent`](crate::RunEvent) kinds are **not** log entries. `eventlog/v1`
//!   has no delta, chunk or progress kind; they remain transient run protocol
//!   data unless an app explicitly persists a complete fact.
//!
//! # Projection schema (`projection/v1`)
//!
//! A projection is derived application state rebuilt from the durable event
//! log. The generic engine ([`ProjectionEngine`]) belongs to the runtime; the
//! projection state schema and reducer ([`ProjectionReducer`]) belong to an
//! app or plugin package (for example the Chat transcript projection). The
//! runtime stores and transports the bounded app-defined state and delta
//! payloads without interpreting them.
//!
//! - [`ProjectionCursor`] identifies a position in one event stream: the last
//!   applied [`EventSequence`] or an empty start before
//!   [`EventSequence::FIRST`]. [`ProjectionCursor::since_sequence`] returns the
//!   next sequence needed, inclusive, and [`ProjectionCursor::classify`]
//!   classifies an incoming sequence as [`ProjectionUpdateOrder::Next`],
//!   [`ProjectionUpdateOrder::Duplicate`], [`ProjectionUpdateOrder::Stale`] or
//!   [`ProjectionUpdateOrder::Gap`].
//! - [`ProjectionCheckpoint`] pairs a cursor with a projection
//!   [`ProjectionRevision`]. Revisions start at
//!   [`ProjectionRevision::INITIAL`] (`0`) and advance by one for each applied
//!   `Next` update, rebuild or checkpoint restore; duplicate and stale updates
//!   change neither the cursor nor the revision.
//! - [`ProjectionSnapshot`] owns the versioned projection state, its
//!   projection identity, instance, stream cursor and revision. It is an owned
//!   read-only derived value and exposes no runtime context, Lua state or UI
//!   handle.
//! - [`ProjectionUpdate`] is the ordered live delta envelope: it references the
//!   source durable entry through [`EventLogRef`] (sequence, event id, stream
//!   and kind tag) and carries a bounded app-defined delta payload.
//! - [`ProjectionReconnectRequest`] is the reconnect handshake. It carries the
//!   last known checkpoint, exposing `since_sequence` and `revision`;
//!   [`ProjectionEngine::reconnect`] answers with
//!   [`ProjectionReconnectOutcome::Resume`] only when the retained live update
//!   history is contiguous from `since_sequence` at that revision, and
//!   otherwise with [`ProjectionReconnectOutcome::RebuildFromLog`] plus a
//!   freshly rebuilt snapshot.
//! - [`ProjectionSpec`], [`ProjectionReducer`], [`ProjectionLimits`],
//!   [`ProjectionApplyOutcome`] and [`ProjectionReconnectResponse`] define the
//!   injectable projection framework: accepted core kinds, deterministic fold
//!   and delta callbacks, bounded state/delta/read/history limits and the
//!   structured results of live update application and reconnect.
//!
//! Rebuild and gap rules:
//!
//! - The durable event log is the source of truth; a projection snapshot is a
//!   derived cache. On a gap, a reconnect whose live history or revision no
//!   longer matches, or a process restart, the engine rebuilds from the log in
//!   ascending per-stream sequence order using the app's reducer and publishes
//!   a new snapshot with a fresh revision and cursor. A full rebuild folds from
//!   `EventSequence::FIRST`; [`ProjectionEngine::restore`] replays entries
//!   strictly after a retained checkpoint cursor.
//! - Applying an update classified as `Next` verifies its durable source
//!   event, advances the cursor to that sequence and advances the revision by
//!   one. `Duplicate` and `Stale` updates are ignored without changing state,
//!   cursor or revision. `Gap` updates are never applied and reject with
//!   [`RuntimeErrorCode::ProjectionRequiresRebuild`](crate::RuntimeErrorCode::ProjectionRequiresRebuild)
//!   so the caller rebuilds from the log instead of publishing partial state.
//! - Reconnect `Resume` continues ordered live updates starting at
//!   `since_sequence` from bounded retained history; `RebuildFromLog` performs
//!   a full rebuild from the durable log and returns the authoritative snapshot
//!   with an empty delta list.
//! - Token deltas are never replayed, persisted or used to rebuild projections.

mod codec;
mod event;
mod file;
mod identity;
mod memory;
mod projection;
mod protocol;
mod recording;
mod service;
mod store;

#[cfg(test)]
mod tests;

pub use codec::{EventLogCodec, EventLogJsonCodec};
pub use event::{
    EventLogEntry, EventLogKind, EventLogKindTag, EventLogRef, MessageEvent, RunStatusChangeEvent,
    ToolCallEvent, ToolResultEvent, UserInputEvent, WorkflowTransitionEvent,
};
pub use file::FileEventLogStore;
pub use identity::{
    EventSequence, EventStreamId, LogEventId, ProjectionCheckpoint, ProjectionCursor, ProjectionId,
    ProjectionRevision, ProjectionUpdateOrder,
};
pub use memory::MemoryEventLogStore;
pub use projection::{
    ProjectionApplyOutcome, ProjectionEngine, ProjectionLimits, ProjectionReconnectOutcome,
    ProjectionReconnectRequest, ProjectionReconnectResponse, ProjectionReducer, ProjectionSnapshot,
    ProjectionSpec, ProjectionUpdate,
};
pub use protocol::{EventLogVersion, ProjectionVersion};
pub(crate) use recording::{
    append_job_transition, append_package_reload, append_run_status, append_tool_call,
    append_tool_result, append_user_input, package_event_stream, run_event_stream,
    tool_event_stream, tool_failure_payload, tool_success_payload, PackageReloadFact,
};
pub use service::{EventLogLimits, EventLogService, EventLogStreamMetadata};
pub use store::EventLogStore;
