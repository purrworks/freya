//! Version markers for the durable event log and projection contracts.

use std::fmt;

/// Version of the durable event log schema carried by every
/// [`EventLogEntry`](crate::durable::EventLogEntry).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventLogVersion {
    /// Version 1, spelled `eventlog/v1` in diagnostics and documentation.
    V1,
}

impl EventLogVersion {
    /// The event log schema version the runtime currently defines.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable version spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "eventlog/v1",
        }
    }
}

impl fmt::Display for EventLogVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Version of the derived projection schema carried by projection snapshots,
/// updates and reconnect requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProjectionVersion {
    /// Version 1, spelled `projection/v1` in diagnostics and documentation.
    V1,
}

impl ProjectionVersion {
    /// The projection schema version the runtime currently defines.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable version spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "projection/v1",
        }
    }
}

impl fmt::Display for ProjectionVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
