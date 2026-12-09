//! Plugin lifecycle states and transactional activation.
//!
//! `PENDING -> LOADING -> ACTIVE -> UNLOADING -> DISPOSED` is the normal path.
//! A load failure enters `FAILED`, which can only move to `UNLOADING` and then
//! `DISPOSED`. Every transition not listed in [`PluginState::can_transition_to`]
//! is rejected with
//! [`KernelErrorCode::InvalidStateTransition`](crate::KernelErrorCode::InvalidStateTransition).
//!
//! Activation is a transaction:
//!
//! ```text
//! load into a staged registry
//!   -> validate dependencies and publication
//!   -> publish all staged services atomically
//!   -> ACTIVE
//! ```
//!
//! Any failure before publication revokes the staged effects and drains them.
//! Staged services were never in the public scope, so rollback leaves no
//! visible registration behind. The original load error is preserved and
//! cleanup errors are reported beside it rather than replacing it.

use std::fmt;
use std::sync::MutexGuard;
use std::sync::{Arc, Mutex};

use crate::context::{PluginContext, StagedServices};
use crate::effect::{plugin_state_for, EffectGroup, EffectGroupState};
use crate::error::KernelError;
use crate::id::{Generation, OwnerId, PluginId};
use crate::plugin::{Plugin, PluginDescriptor};
use crate::scope::Scope;
use crate::service::ServiceEntry;

/// The lifecycle state of one plugin record.
///
/// The kernel stores one current state per plugin. A reload prepares a new
/// activation while the old activation remains `ACTIVE`; the record switches
/// to the new generation only after the new staged set is published. A failed
/// reload leaves the old record active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PluginState {
    /// The plugin is known but loading has not started.
    Pending,
    /// The plugin is executing its load future against a staged registry.
    Loading,
    /// The plugin's services are published and reachable.
    Active,
    /// Revocation has begun and new resolutions should no longer see the
    /// plugin's services.
    Unloading,
    /// The plugin's effects have been drained and the record is being removed.
    Disposed,
    /// The load transaction failed and was rolled back.
    Failed,
}

impl PluginState {
    /// Returns the stable uppercase spelling used in diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Loading => "LOADING",
            Self::Active => "ACTIVE",
            Self::Unloading => "UNLOADING",
            Self::Disposed => "DISPOSED",
            Self::Failed => "FAILED",
        }
    }

    /// Returns whether a direct transition from this state to `next` is
    /// defined.
    ///
    /// `ACTIVE -> LOADING` is not defined. A reload prepares a separate
    /// generation while the active record stays `ACTIVE`; it does not move the
    /// current record backwards.
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Pending, Self::Loading)
                | (Self::Loading, Self::Active)
                | (Self::Loading, Self::Failed)
                | (Self::Active, Self::Unloading)
                | (Self::Failed, Self::Unloading)
                | (Self::Unloading, Self::Disposed)
        )
    }

    /// Applies a lifecycle transition or returns a structured error.
    ///
    /// The state is unchanged when the transition is illegal.
    pub fn transition_to(&mut self, next: Self, plugin: PluginId) -> Result<(), KernelError> {
        if self.can_transition_to(next) {
            *self = next;
            Ok(())
        } else {
            Err(KernelError::invalid_state_transition(plugin, *self, next))
        }
    }
}

impl fmt::Display for PluginState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

pub(crate) struct Activation {
    pub(crate) plugin: Box<dyn Plugin>,
    pub(crate) owner: OwnerId,
    pub(crate) generation: Generation,
    pub(crate) effects: EffectGroup,
    pub(crate) staged: Vec<Arc<ServiceEntry>>,
}

pub(crate) async fn activate(
    plugin: Box<dyn Plugin>,
    descriptor: &PluginDescriptor,
    scope: &Scope,
    generation: Generation,
) -> Result<Activation, KernelError> {
    let plugin_id = descriptor.id();
    let owner = OwnerId::allocate();
    let effects = EffectGroup::new(plugin_id, owner, generation);
    let staged: Arc<StagedServices> = Arc::new(Mutex::new(Vec::new()));
    let declared = descriptor.injections().collect();
    let context = PluginContext::new(
        plugin_id,
        owner,
        generation,
        scope.clone(),
        effects.clone(),
        Arc::clone(&staged),
        declared,
    );

    let mut plugin = plugin;
    match plugin.load(context).await {
        Ok(()) if effects.state() == EffectGroupState::Active => Ok(Activation {
            plugin,
            owner,
            generation,
            effects,
            staged: take_staged(&staged),
        }),
        Ok(()) => {
            let source = KernelError::invalid_state_transition(
                plugin_id,
                plugin_state_for(effects.state()),
                PluginState::Active,
            );
            let error = rollback(
                &effects,
                KernelError::plugin_load_failed(plugin_id, generation, source, Vec::new()),
            )
            .await;
            Err(error)
        }
        Err(source) => {
            let error = rollback(
                &effects,
                KernelError::plugin_load_failed(plugin_id, generation, source, Vec::new()),
            )
            .await;
            Err(error)
        }
    }
}

/// Revokes and drains a failed activation, preserving `source` and appending
/// cleanup failures.
pub(crate) async fn rollback(effects: &EffectGroup, source: KernelError) -> KernelError {
    effects.revoke();
    let report = effects.drain().await;
    if report.is_clean() {
        return source;
    }

    match source {
        KernelError::PluginLoadFailed {
            plugin,
            generation,
            source,
            cleanup,
        } => {
            let mut cleanup = cleanup;
            cleanup.extend(report.failures().iter().cloned());
            KernelError::PluginLoadFailed {
                plugin,
                generation,
                source,
                cleanup,
            }
        }
        other => other,
    }
}

fn take_staged(staged: &Arc<StagedServices>) -> Vec<Arc<ServiceEntry>> {
    let mut staged: MutexGuard<'_, Vec<Arc<ServiceEntry>>> = match staged.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    std::mem::take(&mut *staged)
}
