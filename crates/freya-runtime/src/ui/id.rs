//! Contribution identities and stable node keys.

use std::fmt;

use freya_kernel::KernelName;

/// Identity of one UI view contribution registered by a package.
///
/// A contribution id is chosen by the package when it registers a view and is
/// reported unchanged in every view snapshot. It identifies the view inside
/// one app instance; runtime authority for the view is tracked separately by
/// the contribution registry.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UiContributionId(KernelName);

impl UiContributionId {
    /// Creates a contribution id from a `'static` view name without allocating.
    pub const fn new(id: &'static str) -> Self {
        Self(KernelName::new(id))
    }

    /// Creates a contribution id from dynamically produced text.
    pub fn from_string(id: String) -> Self {
        Self(KernelName::from_string(id))
    }

    /// Returns the textual identity.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl From<&str> for UiContributionId {
    fn from(id: &str) -> Self {
        Self::from_string(id.to_owned())
    }
}

impl From<String> for UiContributionId {
    fn from(id: String) -> Self {
        Self::from_string(id)
    }
}

impl fmt::Display for UiContributionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Stable key of one semantic node inside a view tree.
///
/// Frontends keep local presentation state such as focus, scroll position,
/// selection and IME composition keyed by this value. The runtime rejects
/// duplicate keys within one tree when it validates a view.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UiKey(String);

impl UiKey {
    /// Creates a key from its text.
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// Returns the key text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for UiKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
