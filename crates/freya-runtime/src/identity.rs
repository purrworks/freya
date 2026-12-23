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

    /// Creates an app instance identity for frontend-adapter unit tests.
    ///
    /// This constructor is compiled only when the off-by-default `test-support`
    /// Cargo feature is enabled by downstream adapter tests. Production builds
    /// allocate instance identities in the runtime when an app starts. The value
    /// is a plain identity for constructing owned snapshots in tests and grants
    /// no runtime authority.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn for_test(sequence: u64) -> Self {
        Self(KernelName::from_string(format!(
            "freya.instance.test.{sequence}"
        )))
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

    /// Creates a run identity for frontend-adapter unit tests.
    ///
    /// This constructor is compiled only when the off-by-default `test-support`
    /// Cargo feature is enabled by downstream adapter tests. Production builds
    /// allocate run identities in the runtime when a run starts. The value is a
    /// plain identity for constructing fake driver results in tests and grants
    /// no runtime authority.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn for_test(sequence: u64) -> Self {
        Self(KernelName::from_string(format!(
            "freya.run.test.{sequence}"
        )))
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
