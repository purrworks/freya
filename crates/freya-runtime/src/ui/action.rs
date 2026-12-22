//! Opaque action tokens and the request the Rune adapter sends for one action.

use freya_lua_host::HostValue;

/// An opaque, runtime-issued reference to one declared view action.
///
/// Tokens are created only by the runtime when it validates a view tree and
/// publishes a snapshot. A Lua package never receives or constructs a token:
/// it returns action names as plain data and the runtime replaces them.
/// The Rune adapter receives tokens inside published nodes and cannot forge one.
///
/// Each token binds an app instance, scope, plugin generation, view, action
/// and snapshot revision. The runtime rejects forged, cross-instance, stale or
/// revoked tokens before any Lua callback runs. Token issuance, binding,
/// authorization and revocation are owned by
/// [`UiActionBindings`](crate::ui::UiActionBindings).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UiActionToken(u64);

impl UiActionToken {
    /// Creates an opaque token from a runtime-issued identity.
    ///
    /// Only the runtime's action binding table issues tokens; adapters and
    /// Lua packages receive this value but never construct one.
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl UiActionToken {
    /// Creates an opaque token value for adapter unit tests.
    ///
    /// This constructor is compiled only for this crate's unit tests or when the
    /// off-by-default `test-support` Cargo feature is enabled by downstream adapter
    /// tests. It is not part of the production contract: normal builds do not
    /// expose it, and the runtime rejects every token that its own binding table
    /// did not issue.
    #[doc(hidden)]
    pub const fn for_test(raw: u64) -> Self {
        Self(raw)
    }
}

/// User input for one runtime-authorized view action.
///
/// The request carries the opaque [`UiActionToken`] taken from the published
/// node and the bounded [`HostValue`] payload collected from the frontend's
/// input state. The runtime resolves the token, validates it against its
/// binding and only then invokes the view's Lua action callback on its realm
/// owner thread.
#[derive(Clone, Debug, PartialEq)]
pub struct UiActionRequest {
    token: UiActionToken,
    values: HostValue,
}

impl UiActionRequest {
    /// Creates a request for one issued token and its user input values.
    pub fn new(token: UiActionToken, values: HostValue) -> Self {
        Self { token, values }
    }

    /// Returns the opaque token that authorizes this request.
    pub const fn token(&self) -> UiActionToken {
        self.token
    }

    /// Returns the input values supplied by the frontend.
    pub fn values(&self) -> &HostValue {
        &self.values
    }

    /// Consumes the request and returns its input values.
    pub fn into_values(self) -> HostValue {
        self.values
    }
}
