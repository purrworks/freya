//! The Lua execution host that creates realms and carries the dispatcher.

use std::sync::Arc;

use crate::bridge::HostDispatcher;
use crate::error::LuaHostError;
use crate::realm::{RealmHandle, RealmLimits};
use crate::trust::RealmTrustMode;

/// The host that creates Lua realms and dispatches their capability calls.
#[derive(Clone)]
pub struct LuaHost {
    inner: Arc<LuaHostInner>,
}

struct LuaHostInner {
    dispatcher: Arc<dyn HostDispatcher>,
    limits: RealmLimits,
    trust_mode: RealmTrustMode,
}

impl LuaHost {
    /// Creates a host with the default App Managed realm budget and trust
    /// mode.
    pub fn new(dispatcher: Arc<dyn HostDispatcher>) -> Self {
        Self {
            inner: Arc::new(LuaHostInner {
                dispatcher,
                limits: RealmLimits::default(),
                trust_mode: RealmTrustMode::AppManaged,
            }),
        }
    }

    /// Creates a host with an explicit realm budget and App Managed trust
    /// mode.
    ///
    /// # Errors
    ///
    /// A budget that cannot be enforced is rejected.
    pub fn with_limits(
        dispatcher: Arc<dyn HostDispatcher>,
        limits: RealmLimits,
    ) -> Result<Self, LuaHostError> {
        Self::with_policy(dispatcher, limits, RealmTrustMode::AppManaged)
    }

    /// Creates a host whose realms use `trust_mode` and the default realm
    /// budget.
    ///
    /// # Errors
    ///
    /// A trust mode that cannot be enforced is rejected with `INVALID_CONFIG`.
    pub fn with_trust_mode(
        dispatcher: Arc<dyn HostDispatcher>,
        trust_mode: RealmTrustMode,
    ) -> Result<Self, LuaHostError> {
        Self::with_policy(dispatcher, RealmLimits::default(), trust_mode)
    }

    /// Creates a host with an explicit realm budget and trust mode.
    ///
    /// # Errors
    ///
    /// A budget or trust mode that cannot be enforced is rejected with
    /// `INVALID_CONFIG`.
    pub fn with_policy(
        dispatcher: Arc<dyn HostDispatcher>,
        limits: RealmLimits,
        trust_mode: RealmTrustMode,
    ) -> Result<Self, LuaHostError> {
        limits.validate()?;
        trust_mode.ensure_enforceable()?;
        Ok(Self {
            inner: Arc::new(LuaHostInner {
                dispatcher,
                limits,
                trust_mode,
            }),
        })
    }

    /// Returns the default realm budget for new realms.
    pub fn limits(&self) -> RealmLimits {
        self.inner.limits
    }

    /// Returns the default trust mode for new realms.
    pub fn trust_mode(&self) -> RealmTrustMode {
        self.inner.trust_mode
    }

    /// Starts one empty Lua realm with the host's configured trust mode on its
    /// own owner thread.
    pub fn start_realm(&self) -> Result<RealmHandle, LuaHostError> {
        self.start_realm_with_trust(self.inner.trust_mode)
    }

    /// Starts one empty Lua realm with an explicit host-selected trust mode.
    ///
    /// This is a Rust-only host decision: no manifest field, Lua package or
    /// callback can select or upgrade a realm's trust mode. The default
    /// [`LuaHost::start_realm`] keeps the host's configured mode, which is
    /// [`RealmTrustMode::AppManaged`] for [`LuaHost::new`] and
    /// [`LuaHost::with_limits`].
    ///
    /// # Errors
    ///
    /// A trust mode this slice cannot enforce fails closed with
    /// `INVALID_CONFIG`.
    pub fn start_realm_with_trust(
        &self,
        trust_mode: RealmTrustMode,
    ) -> Result<RealmHandle, LuaHostError> {
        trust_mode.ensure_enforceable()?;
        RealmHandle::start(
            self.inner.limits,
            Arc::clone(&self.inner.dispatcher),
            trust_mode,
        )
    }
}
