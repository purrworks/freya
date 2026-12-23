//! Profile schema version marker.

use std::fmt;

/// Version of the host profile schema carried by every
/// [`Profile`](crate::profile::Profile).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProfileVersion {
    /// Version 1, spelled `profile/v1` in profile files and diagnostics.
    V1,
}

impl ProfileVersion {
    /// The profile schema version this runtime currently defines.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable version spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "profile/v1",
        }
    }
}

impl fmt::Display for ProfileVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
