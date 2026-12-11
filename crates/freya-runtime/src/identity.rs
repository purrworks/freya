//! Runtime-owned application and run identities.

use std::fmt;

use freya_kernel::KernelName;

/// One running application instance.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AppInstanceId(KernelName);

impl AppInstanceId {
    pub(crate) fn from_name(name: KernelName) -> Self {
        Self(name)
    }

    /// Returns the shared kernel name used in call contexts and diagnostics.
    pub fn as_name(&self) -> &KernelName {
        &self.0
    }

    /// Returns the textual identity.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for AppInstanceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One cancellable Lua application run.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId(KernelName);

impl RunId {
    pub(crate) fn from_name(name: KernelName) -> Self {
        Self(name)
    }

    /// Returns the shared kernel name used in call contexts and diagnostics.
    pub fn as_name(&self) -> &KernelName {
        &self.0
    }

    /// Returns the textual identity.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
