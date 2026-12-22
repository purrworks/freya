//! Durable event identities, per-stream sequences and projection positions.

use std::cmp::Ordering;
use std::fmt;

use crate::error::{RuntimeError, RuntimeErrorCode};

/// Maximum UTF-8 byte length of an event stream identity.
const MAX_STREAM_ID_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a projection identity.
const MAX_PROJECTION_ID_BYTES: usize = 256;

/// Maximum UTF-8 byte length of an app instance identity carried by durable
/// records.
pub(super) const MAX_INSTANCE_ID_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a run identity carried by durable records.
pub(super) const MAX_RUN_ID_BYTES: usize = 256;

/// Opaque, non-zero identity assigned to one durable event log entry.
///
/// The runtime allocates an identity once when an entry is created; it stays
/// stable across reads, references and projection updates. It is distinct from
/// per-stream [`EventSequence`] ordering and from live kernel event identities.
/// Zero is reserved, so [`LogEventId::new`] rejects it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogEventId(u64);

impl LogEventId {
    /// Creates an event identity from a non-zero number.
    ///
    /// Returns `None` when `value` is zero.
    pub const fn new(value: u64) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the numeric identity.
    pub const fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for LogEventId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "log-event:{}", self.0)
    }
}

/// Identity of one logical event stream within an app instance.
///
/// An app instance may own several independent streams, for example a
/// conversation, a workflow or a run. Sequences are ordered within one stream
/// only; two streams never share ordering state. The identity is a validated
/// bounded label owned by the caller and carries no runtime authority.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventStreamId(String);

impl EventStreamId {
    /// Maximum UTF-8 byte length of an event stream identity.
    pub const MAX_BYTES: usize = MAX_STREAM_ID_BYTES;

    /// Creates a validated event stream identity.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `id` is empty or
    /// longer than [`EventStreamId::MAX_BYTES`] UTF-8 bytes.
    pub fn new(id: impl Into<String>) -> Result<Self, RuntimeError> {
        let id = id.into();
        validate_label("event stream id", &id, Self::MAX_BYTES)?;
        Ok(Self(id))
    }

    /// Returns the stream identity text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EventStreamId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Per-stream monotonic sequence assigned to one durable event log entry.
///
/// The runtime assigns one sequence per stream in append order, starting at
/// [`EventSequence::FIRST`]. Sequences strictly increase within one stream, are
/// never reused and have no meaning across streams. Zero is reserved and
/// [`EventSequence::new`] rejects it, so a value always denotes a real entry.
/// Stepping past the sequence space returns `None` instead of wrapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventSequence(u64);

impl EventSequence {
    /// The sequence assigned to the first durable entry of a stream.
    pub const FIRST: Self = Self(1);

    /// Creates a sequence from a non-zero number.
    ///
    /// Returns `None` when `value` is zero.
    pub const fn new(value: u64) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the numeric sequence.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns the next sequence in the same stream's order, or `None` when
    /// the sequence space is exhausted.
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

impl fmt::Display for EventSequence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Identity of one app-defined projection.
///
/// The projection schema and reducer belong to an app or plugin Lua package;
/// the runtime's generic projection engine uses this validated bounded name to
/// address the projection without assigning application semantics. It carries
/// no runtime authority.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectionId(String);

impl ProjectionId {
    /// Maximum UTF-8 byte length of a projection identity.
    pub const MAX_BYTES: usize = MAX_PROJECTION_ID_BYTES;

    /// Creates a validated projection identity.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `id` is empty or
    /// longer than [`ProjectionId::MAX_BYTES`] UTF-8 bytes.
    pub fn new(id: impl Into<String>) -> Result<Self, RuntimeError> {
        let id = id.into();
        validate_label("projection id", &id, Self::MAX_BYTES)?;
        Ok(Self(id))
    }

    /// Returns the projection identity text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProjectionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Monotonic revision of one derived projection snapshot.
///
/// A projection revision starts at [`ProjectionRevision::INITIAL`] (`0`) for
/// the empty projection and advances by one for each applied
/// [`ProjectionUpdateOrder::Next`] update, rebuild or checkpoint restore. Zero is a real initial
/// revision, not the absence of a measurement; cursor absence is represented
/// by `Option<EventSequence>` in [`ProjectionCursor`]. Stepping past the
/// revision space returns `None` instead of wrapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectionRevision(u64);

impl ProjectionRevision {
    /// The initial revision of a projection before any durable entry is
    /// applied.
    pub const INITIAL: Self = Self(0);

    /// Creates a revision from its numeric value.
    ///
    /// Zero is the initial revision and is valid.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the numeric revision.
    pub const fn value(self) -> u64 {
        self.0
    }

    /// Returns the next revision, or `None` when the revision space is
    /// exhausted.
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

impl fmt::Display for ProjectionRevision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Cursor identifying how much of one event stream a projection applied.
///
/// A cursor is bound to one [`EventStreamId`] and holds the last applied
/// [`EventSequence`], or `None` before the first entry. It is owned plain
/// data: two cursors are equal when they name the same stream and position,
/// and ordering compares stream text first and then the last applied sequence
/// so cursors can key ordered maps and deduplicate replay. Comparison across
/// different streams is lexical and does not imply log order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectionCursor {
    stream_id: EventStreamId,
    last_sequence: Option<EventSequence>,
}

impl ProjectionCursor {
    /// Creates a cursor at the start of a stream, before any entry is applied.
    pub fn start(stream_id: EventStreamId) -> Self {
        Self {
            stream_id,
            last_sequence: None,
        }
    }

    /// Creates a cursor after applying `sequence` on `stream_id`.
    pub fn after(stream_id: EventStreamId, sequence: EventSequence) -> Self {
        Self {
            stream_id,
            last_sequence: Some(sequence),
        }
    }

    /// Returns the stream this cursor applies to.
    pub fn stream_id(&self) -> &EventStreamId {
        &self.stream_id
    }

    /// Returns the last applied sequence, or `None` before the first entry.
    pub const fn last_sequence(&self) -> Option<EventSequence> {
        self.last_sequence
    }

    /// Returns the first sequence the projection still needs, inclusive.
    ///
    /// An empty cursor starts at [`EventSequence::FIRST`]. A cursor after the
    /// maximum sequence returns `None` because no further sequence can exist.
    pub fn since_sequence(&self) -> Option<EventSequence> {
        match self.last_sequence {
            None => Some(EventSequence::FIRST),
            Some(sequence) => sequence.next(),
        }
    }

    /// Classifies an incoming durable sequence against this cursor.
    ///
    /// [`ProjectionUpdateOrder::Next`] is exactly the next sequence after the
    /// cursor and is applied. [`ProjectionUpdateOrder::Duplicate`] repeats the
    /// last applied sequence and is ignored. [`ProjectionUpdateOrder::Stale`]
    /// predates the cursor out of order and is ignored without rewinding.
    /// [`ProjectionUpdateOrder::Gap`] is ahead of the next expected sequence,
    /// so missing durable facts exist and the projection must rebuild from the
    /// event log instead of applying the update.
    pub fn classify(&self, sequence: EventSequence) -> ProjectionUpdateOrder {
        match self.last_sequence {
            None => {
                if sequence == EventSequence::FIRST {
                    ProjectionUpdateOrder::Next
                } else {
                    ProjectionUpdateOrder::Gap
                }
            }
            Some(last) => match sequence.cmp(&last) {
                Ordering::Less => ProjectionUpdateOrder::Stale,
                Ordering::Equal => ProjectionUpdateOrder::Duplicate,
                Ordering::Greater => match last.next() {
                    Some(next) if sequence == next => ProjectionUpdateOrder::Next,
                    _ => ProjectionUpdateOrder::Gap,
                },
            },
        }
    }
}

impl fmt::Display for ProjectionCursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.last_sequence {
            Some(sequence) => write!(formatter, "{}@{}", self.stream_id, sequence.get()),
            None => write!(formatter, "{}@start", self.stream_id),
        }
    }
}

/// Ordering decision for one incoming projection update sequence.
///
/// These variants are the contract for duplicate, stale, out-of-order and gap
/// handling in the generic projection engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProjectionUpdateOrder {
    /// The exact next sequence after the cursor; apply the update.
    Next,
    /// The sequence was already applied at the cursor; ignore the replay.
    Duplicate,
    /// The sequence predates the cursor; ignore it without rewinding.
    Stale,
    /// The sequence is ahead of the next expected sequence; durable entries are
    /// missing, so never apply the update and rebuild from the event log.
    Gap,
}

impl ProjectionUpdateOrder {
    /// Returns the stable lowercase ordering spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Next => "next",
            Self::Duplicate => "duplicate",
            Self::Stale => "stale",
            Self::Gap => "gap",
        }
    }
}

impl fmt::Display for ProjectionUpdateOrder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Durable position of one projection snapshot.
///
/// A checkpoint pairs the applied [`ProjectionCursor`] with the snapshot's
/// [`ProjectionRevision`]. It is the ownership boundary between durable event
/// order and derived projection state: the cursor names the last durable
/// entry included in the state, and the revision names how many projection
/// commits the generic engine has published.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectionCheckpoint {
    cursor: ProjectionCursor,
    revision: ProjectionRevision,
}

impl ProjectionCheckpoint {
    /// Creates a checkpoint from a cursor and revision.
    pub fn new(cursor: ProjectionCursor, revision: ProjectionRevision) -> Self {
        Self { cursor, revision }
    }

    /// Returns the applied event stream cursor.
    pub fn cursor(&self) -> &ProjectionCursor {
        &self.cursor
    }

    /// Returns the stream the projection applies to.
    pub fn stream_id(&self) -> &EventStreamId {
        self.cursor.stream_id()
    }

    /// Returns the last applied sequence, or `None` before the first entry.
    pub const fn last_sequence(&self) -> Option<EventSequence> {
        self.cursor.last_sequence()
    }

    /// Returns the first sequence still needed, inclusive.
    pub fn since_sequence(&self) -> Option<EventSequence> {
        self.cursor.since_sequence()
    }

    /// Returns the projection snapshot revision at this checkpoint.
    pub const fn revision(&self) -> ProjectionRevision {
        self.revision
    }
}

pub(super) fn validate_label(
    kind: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), RuntimeError> {
    if value.is_empty() || value.len() > max_bytes {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} must be 1 to {max_bytes} UTF-8 bytes"),
        ));
    }
    Ok(())
}
