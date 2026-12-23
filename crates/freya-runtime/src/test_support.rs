//! Test-only constructors for downstream frontend adapter tests.
//!
//! The `test-support` Cargo feature is off by default. Everything in this
//! module is hidden from the production contract and grants no runtime
//! authority: it only lets a downstream adapter test build a real
//! [`Runtime`](crate::Runtime) without depending on purr-kit to construct a
//! model provider. The provider-less constructor rejects every model
//! operation, so tests exercise app startup, UI snapshots and action dispatch
//! without a scripted model.

use crate::Runtime;

impl Runtime {
    /// Creates a real runtime with a deterministic unavailable model provider.
    ///
    /// This constructor is compiled only when the off-by-default `test-support`
    /// Cargo feature is enabled by downstream adapter tests. It delegates to
    /// [`Runtime::without_provider`], so it starts the same host executor,
    /// kernel and Lua host and rejects every model operation with a structured
    /// unsupported provider error. It grants no plugin, token, binding or
    /// capability authority and is not part of the production contract.
    #[doc(hidden)]
    pub fn for_test() -> Self {
        Self::without_provider()
    }
}
