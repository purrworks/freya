//! Explicit Lua realm trust modes and their enforceable policy.
//!
//! The trust mode is chosen only by the Rust host caller that constructs a
//! [`LuaHost`](crate::LuaHost) or starts a [`RealmHandle`](crate::RealmHandle).
//! No package manifest, Lua chunk, Lua callback or Lua table can request,
//! infer or upgrade it.

use mlua::StdLib;

use crate::error::{LuaHostError, LuaHostErrorCode};

/// The trust mode of one Lua realm.
///
/// [`RealmTrustMode::AppManaged`] is the default and keeps the narrow
/// application standard-library whitelist. [`RealmTrustMode::HostTrusted`] is
/// an explicit host-equivalent trust installation for first-party host code.
/// [`RealmTrustMode::WorkerSandboxed`] names the target process-isolated mode
/// but cannot be enforced in this slice, so selecting it fails closed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RealmTrustMode {
    /// Default application trust.
    ///
    /// The realm loads only the `table`, `string`, `math` and `utf8`
    /// extension libraries. The ambient `io`, `os`, `debug` and `package`
    /// libraries, the base-library `dofile`, `loadfile`, `load`,
    /// `collectgarbage` and `print` doors and the ambient `coroutine` table
    /// are removed before package code runs. A host-provided immutable
    /// `require` loads only package-local pure Lua `.lua` modules from the
    /// package's canonical module root with a bounded source size, cycle
    /// detection, per-realm caching and the realm's instruction and memory
    /// limits; inline packages without a module root fail module loading
    /// closed. Tracked `freya.async` tasks use a private continuation bridge
    /// under the shared realm instruction hook.
    #[default]
    AppManaged,
    /// Explicit host-equivalent trust for first-party host plugins.
    ///
    /// The realm loads mlua's complete safe Lua standard library: the base
    /// library (`load`, `loadfile`, `dofile`, `collectgarbage`, `print`),
    /// `coroutine`, `table`, `io`, `os`, `string`, `utf8`, `math` and
    /// `package` with filesystem Lua-module `require`. This exposes ambient
    /// host authority: `io`, `os` (including `os.execute` and `os.exit`) and
    /// file loading are available and are not capability-confined. Host
    /// Trusted keeps this ambient `package`/`require` behaviour; the
    /// App Managed package-local module root and cache do not narrow or
    /// replace it.
    ///
    /// `debug` and dynamic native C-module loading (`package.loadlib` and the
    /// C-module searcher) remain unavailable because mlua's safe state
    /// constructor rejects the `debug` library and disables C modules. That
    /// restriction is a safe-state boundary, not a capability boundary. Realm
    /// instruction and memory limits still apply to every Host Trusted realm.
    HostTrusted,
    /// Target process-isolated trust mode for untrusted code.
    ///
    /// Separate-process isolation, an RPC-only host API and an OS sandbox are
    /// not implemented in this slice. Selecting this mode fails closed with
    /// [`LuaHostErrorCode::InvalidConfig`] instead of downgrading to a weaker
    /// trust boundary.
    WorkerSandboxed,
}

impl RealmTrustMode {
    /// Returns the stable label used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AppManaged => "app_managed",
            Self::HostTrusted => "host_trusted",
            Self::WorkerSandboxed => "worker_sandboxed",
        }
    }

    /// Returns whether this slice can enforce the mode.
    pub const fn is_enforceable(self) -> bool {
        matches!(self, Self::AppManaged | Self::HostTrusted)
    }

    /// Rejects a requested mode this slice cannot enforce.
    ///
    /// # Errors
    ///
    /// Returns [`LuaHostErrorCode::InvalidConfig`] for Worker Sandboxed
    /// realms because process isolation is not implemented yet.
    pub fn ensure_enforceable(self) -> Result<(), LuaHostError> {
        if self.is_enforceable() {
            Ok(())
        } else {
            Err(unsupported_mode_error(self))
        }
    }

    pub(crate) fn standard_libraries(self) -> Result<StdLib, LuaHostError> {
        match self {
            Self::AppManaged => Ok(StdLib::TABLE
                | StdLib::STRING
                | StdLib::MATH
                | StdLib::UTF8
                | StdLib::COROUTINE),
            Self::HostTrusted => Ok(StdLib::ALL_SAFE),
            Self::WorkerSandboxed => Err(unsupported_mode_error(self)),
        }
    }
}

fn unsupported_mode_error(mode: RealmTrustMode) -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::InvalidConfig,
        format!(
            "the `{}` Lua trust mode cannot be enforced: process-isolated Worker Sandboxed realms are not implemented",
            mode.as_str()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_managed_is_the_default_trust_mode() {
        assert_eq!(RealmTrustMode::default(), RealmTrustMode::AppManaged);
        assert_eq!(RealmTrustMode::AppManaged.as_str(), "app_managed");
        assert_eq!(RealmTrustMode::HostTrusted.as_str(), "host_trusted");
        assert_eq!(RealmTrustMode::WorkerSandboxed.as_str(), "worker_sandboxed");
    }

    #[test]
    fn only_app_managed_and_host_trusted_are_enforceable() {
        assert!(RealmTrustMode::AppManaged.is_enforceable());
        assert!(RealmTrustMode::HostTrusted.is_enforceable());
        assert!(!RealmTrustMode::WorkerSandboxed.is_enforceable());
        assert!(RealmTrustMode::AppManaged.ensure_enforceable().is_ok());
        assert!(RealmTrustMode::HostTrusted.ensure_enforceable().is_ok());
        let error = match RealmTrustMode::WorkerSandboxed.ensure_enforceable() {
            Ok(()) => panic!("Worker Sandboxed must fail closed"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::InvalidConfig);
        assert!(error.message().contains("worker_sandboxed"));
    }
}
