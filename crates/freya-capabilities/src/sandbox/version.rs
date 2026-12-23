//! Version of the sandbox policy, plan and enforcement vocabulary.

use std::fmt;

/// Version of the host-owned sandbox capability contract.
///
/// The stable `sandbox/v1` spelling identifies the closed policy, enforcement
/// and plan vocabulary. A host composition maps its own `capability/v1`
/// approvals onto this adapter contract at the wiring seam; `freya-capabilities`
/// stays independent of `freya-runtime`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SandboxVersion {
    /// Version 1, spelled `sandbox/v1` in diagnostics and contracts.
    V1,
}

impl SandboxVersion {
    /// The sandbox vocabulary version this crate currently implements.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable version spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "sandbox/v1",
        }
    }
}

impl fmt::Display for SandboxVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
