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
//! create a private child scope
//!   -> load into staged provider and private registries
//!   -> validate dependencies and publication
//!   -> publish all staged services atomically
//!   -> ACTIVE
//! ```
//!
//! Any failure before publication revokes the staged effects, drains them and
//! closes the private scope. Staged services were never in a public scope, so
//! rollback leaves no visible registration behind. The original load error is
//! preserved and cleanup errors are reported beside it rather than replacing
//! it.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::context::{PluginContext, StagedRegistrations};
use crate::effect::{plugin_state_for, EffectGroup, EffectGroupState};
use crate::error::{KernelError, PanicStage};
use crate::event::{EventRegistry, EventSubscription};
use crate::id::{Generation, OwnerId, PluginId};
use crate::plugin::{Plugin, PluginDescriptor};
use crate::scope::{Scope, ScopeVisibility};
use crate::service::ServiceEntry;
use crate::unwind::{catch_sync, CatchUnwind};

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
    pub(crate) scope: Scope,
    pub(crate) provides: Vec<Arc<ServiceEntry>>,
    pub(crate) private: Vec<Arc<ServiceEntry>>,
    pub(crate) events: Vec<EventSubscription>,
    pub(crate) token: Arc<ActivationToken>,
}

/// The liveness of one activation as observed from code that outlives it.
///
/// A plugin context, an event handler context and the kernel's record share
/// this token. It becomes live when the activation's registrations commit and
/// is revoked when the activation stops serving. A stale context can still
/// read metadata it already holds, but it can no longer publish a service,
/// subscribe to an event or emit one; those paths return
/// [`KernelErrorCode::StaleGeneration`](crate::KernelErrorCode::StaleGeneration).
#[derive(Debug)]
pub(crate) struct ActivationToken {
    owner: OwnerId,
    generation: Generation,
    published: AtomicBool,
    revoked: AtomicBool,
}

/// A cloneable, read-only view of one activation's commit and revoke state.
///
/// A plugin may keep this handle after `Plugin::load` returns and use it to
/// publish its own projections only after the kernel committed the activation.
/// A handle obtained during `load` reports
/// [`is_published`](Self::is_published) as `false` until the activation's
/// services and subscriptions commit, and a failed or rolled-back activation
/// never becomes published. Revocation is independent of publication: a
/// published activation reports [`is_live`](Self::is_live) as `false` once the
/// kernel revokes it.
pub struct ActivationHandle {
    token: Arc<ActivationToken>,
}

impl ActivationHandle {
    pub(crate) fn new(token: Arc<ActivationToken>) -> Self {
        Self { token }
    }

    /// Returns whether the activation's staged registrations have committed.
    pub fn is_published(&self) -> bool {
        self.token.is_published()
    }

    /// Returns whether the activation is both published and not revoked.
    pub fn is_live(&self) -> bool {
        self.token.is_live()
    }
}

impl Clone for ActivationHandle {
    fn clone(&self) -> Self {
        Self {
            token: Arc::clone(&self.token),
        }
    }
}

impl std::fmt::Debug for ActivationHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ActivationHandle")
            .field("owner", &self.token.owner())
            .field("generation", &self.token.generation())
            .field("published", &self.token.is_published())
            .field("revoked", &self.token.is_revoked())
            .finish()
    }
}

impl ActivationToken {
    fn new(owner: OwnerId, generation: Generation) -> Self {
        Self {
            owner,
            generation,
            published: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
        }
    }

    pub(crate) const fn owner(&self) -> OwnerId {
        self.owner
    }

    pub(crate) const fn generation(&self) -> Generation {
        self.generation
    }

    pub(crate) fn is_published(&self) -> bool {
        self.published.load(Ordering::Acquire)
    }

    pub(crate) fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    pub(crate) fn is_live(&self) -> bool {
        self.is_published() && !self.revoked.load(Ordering::Acquire)
    }

    pub(crate) fn publish(&self) {
        self.published.store(true, Ordering::Release);
    }

    pub(crate) fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }
}

pub(crate) async fn activate(
    plugin: Box<dyn Plugin>,
    descriptor: &PluginDescriptor,
    provider: &Scope,
    events: &Arc<EventRegistry>,
    generation: Generation,
) -> Result<Activation, KernelError> {
    let plugin_id = descriptor.id();
    let owner = OwnerId::allocate();
    let effects = EffectGroup::new(plugin_id.clone(), owner, generation);
    let staged = Arc::new(StagedRegistrations::new());
    let declared = descriptor.injections().collect();
    let provides = descriptor.provides().to_vec();
    let scope = provider.create_child(ScopeVisibility::Inherit)?;
    let token = Arc::new(ActivationToken::new(owner, generation));
    let context = PluginContext::new(
        plugin_id.clone(),
        owner,
        generation,
        scope.clone(),
        provider.clone(),
        effects.clone(),
        Arc::clone(&staged),
        declared,
        provides,
        Arc::clone(&token),
        Arc::clone(events),
    );

    let mut plugin = plugin;
    let loaded = match catch_sync(|| plugin.load(context)) {
        Ok(future) => match CatchUnwind::new(future).await {
            Ok(result) => result,
            Err(_payload) => Err(KernelError::plugin_panicked(
                plugin_id.clone(),
                generation,
                PanicStage::Load,
            )),
        },
        Err(_payload) => Err(KernelError::plugin_panicked(
            plugin_id.clone(),
            generation,
            PanicStage::Load,
        )),
    };
    match loaded {
        Ok(()) if effects.state() == EffectGroupState::Active => {
            let (provides, private, events) = staged.take();
            Ok(Activation {
                plugin,
                owner,
                generation,
                effects,
                scope,
                provides,
                private,
                events,
                token,
            })
        }
        Ok(()) => {
            let source = KernelError::invalid_state_transition(
                plugin_id.clone(),
                plugin_state_for(effects.state()),
                PluginState::Active,
            );
            let error = rollback(
                &effects,
                KernelError::plugin_load_failed(plugin_id, generation, source, Vec::new()),
            )
            .await;
            scope.close();
            Err(error)
        }
        Err(source) => {
            let error = rollback(
                &effects,
                KernelError::plugin_load_failed(plugin_id, generation, source, Vec::new()),
            )
            .await;
            scope.close();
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
