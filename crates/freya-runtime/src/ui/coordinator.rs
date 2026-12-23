//! Runtime UI coordination for Lua view contributions.
//!
//! One coordinator belongs to one app instance. It wraps the instance's
//! [`UiRenderScheduler`] as the single committed store and action-binding
//! authority, tracks activation contribution claims and Lua render targets,
//! and owns the non-blocking wake/drain signals used by the instance's render
//! task. Frontends never see this type; they consume owned snapshots through
//! [`RuntimeHandle`](crate::RuntimeHandle).
//!
//! Slot and duplicate policy:
//!
//! - An app package may contribute views in `main`, `sidebar`, `panel` and
//!   `status`.
//! - A private plugin package may contribute views only in `sidebar`, `panel`
//!   and `status`. A private plugin that declares `main` fails its activation
//!   with the stable adapter code `UI_SLOT_UNAUTHORIZED`; it is never
//!   published.
//! - A contribution id must be unique inside one app instance. A second
//!   package claiming an id owned by another plugin or generation fails its
//!   activation with `UI_CONTRIBUTION_DUPLICATE`.
//! - A new generation of the same plugin may stage replacement claims for its
//!   own contribution ids while the old committed claims, targets, trees,
//!   tokens and assets keep serving. Releasing the replaced generation commits
//!   the live staged replacement atomically, removes contributions the new
//!   generation no longer declares and revokes old-generation assets. A failed
//!   staged activation rolls back only its staged claims and leaves the old
//!   generation's claims, trees, tokens and assets unchanged.
//!
//! Evidence of a failed activation is rolled back by the kernel effect group:
//! the claim is released and no view, token or snapshot reaches the store.
//!
//! Rendering: the instance's single render task wakes on a coalescing
//! notification, takes the next runnable job from the scheduler and invokes
//! the owning package's view callback on its realm owner thread through
//! `LuaPackageRuntime::render_view`. The callback receives a bounded read-only
//! [`HostValue`](freya_lua_host::HostValue) context map whose string fields are
//! `instance`, `view`, `slot` and `plugin`; callbacks may ignore it. The
//! returned value is validated and committed atomically with fresh action
//! tokens by the scheduler, while the task holds no scheduler or coordinator
//! lock across `.await`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_kernel::{ActivationHandle, Generation, KernelError, PluginId, ScopeId};
use freya_lua_host::{
    LuaHostError, LuaHostErrorCode, LuaUiActionRegistration, LuaViewRegistration,
};
use tokio::sync::{watch, Notify};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;
use crate::ui::{
    UiActionBinding, UiActionIssuer, UiActionToken, UiAssetId, UiAssetPixels, UiAssetStore,
    UiContributionId, UiLimits, UiRenderScheduler, UiSlot, UiSnapshot, UiViewRegistration,
};

/// Adapter name used when an activation fails runtime UI contribution policy.
pub(crate) const RUNTIME_UI_ADAPTER: &str = "freya-runtime";
/// Stable adapter code for a private plugin claiming the main slot.
pub(crate) const UI_SLOT_UNAUTHORIZED_CODE: &str = "UI_SLOT_UNAUTHORIZED";
/// Stable adapter code for a duplicate contribution id in one instance.
pub(crate) const UI_CONTRIBUTION_DUPLICATE_CODE: &str = "UI_CONTRIBUTION_DUPLICATE";
/// Stable adapter code for an unparseable or missing view descriptor field.
pub(crate) const UI_VIEW_INVALID_CODE: &str = "UI_VIEW_INVALID";
/// Stable adapter code for a claim after the instance stopped.
pub(crate) const UI_INSTANCE_CLOSED_CODE: &str = "UI_INSTANCE_CLOSED";
/// Stable adapter code for a second staged generation of one plugin.
pub(crate) const UI_ACTIVATION_STAGED_CODE: &str = "UI_ACTIVATION_STAGED";

/// Which package role owns a Lua package activation.
///
/// The role is assigned by the runtime composition root and is never supplied
/// by Lua code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LuaPackageRole {
    /// The launchable app package. It may use every `ui/v1` slot.
    App,
    /// A private plugin package mounted by the app instance. It may not claim
    /// the `main` surface.
    PrivatePlugin,
}

/// The activation inputs for one UI contribution claim.
pub(crate) struct ClaimActivation<'a> {
    pub(crate) plugin_id: &'a PluginId,
    pub(crate) generation: Generation,
    pub(crate) scope_id: ScopeId,
    pub(crate) activation: Option<ActivationHandle>,
    pub(crate) role: LuaPackageRole,
    pub(crate) views: &'a [LuaViewRegistration],
    pub(crate) actions: &'a [LuaUiActionRegistration],
}

impl LuaPackageRole {
    /// Returns whether this role may publish a view into `slot`.
    pub(crate) fn allows_slot(self, slot: UiSlot) -> bool {
        match self {
            Self::App => true,
            Self::PrivatePlugin => !matches!(slot, UiSlot::Main),
        }
    }
}

/// Committed render target of one Lua view contribution.
#[derive(Clone, Debug)]
pub(crate) struct UiViewTarget {
    view_id: String,
    slot: UiSlot,
    plugin_id: PluginId,
    generation: Generation,
}

impl UiViewTarget {
    /// Returns the view id registered in Lua.
    pub(crate) fn view_id(&self) -> &str {
        &self.view_id
    }

    /// Returns the authorized semantic slot of the view.
    pub(crate) const fn slot(&self) -> UiSlot {
        self.slot
    }

    /// Returns the plugin that owns the view activation.
    pub(crate) fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    /// Returns the activation generation that owns the view callback.
    pub(crate) const fn generation(&self) -> Generation {
        self.generation
    }
}

#[derive(Clone, Debug)]
struct ClaimedView {
    contribution_id: UiContributionId,
    view_id: String,
    slot: UiSlot,
    title: Option<String>,
    declared_actions: BTreeSet<String>,
    plugin_id: PluginId,
    generation: Generation,
    scope_id: ScopeId,
    committed: bool,
}

#[derive(Clone, Debug)]
struct StagedGeneration {
    generation: Generation,
    activation: Option<ActivationHandle>,
}

impl StagedGeneration {
    /// A staged generation without a kernel activation handle is treated as
    /// live, which keeps coordinator unit tests independent of the kernel.
    fn is_live(&self) -> bool {
        self.activation
            .as_ref()
            .is_none_or(ActivationHandle::is_live)
    }
}

#[derive(Default)]
struct ClaimState {
    claims: BTreeMap<UiContributionId, ClaimedView>,
    replacements: BTreeMap<UiContributionId, ClaimedView>,
    targets: BTreeMap<UiContributionId, UiViewTarget>,
    staged_generations: BTreeMap<PluginId, StagedGeneration>,
}

/// Decrements the coordinator active-action count when an action future ends,
/// including cancellation or future drop while the Lua callback continues.
pub(crate) struct UiActionGuard {
    coordinator: Arc<UiCoordinator>,
    finished: bool,
}

impl UiActionGuard {
    /// Finishes the action scope on the normal path without waking the render
    /// actor; the caller owns the explicit post-action render trigger.
    pub(crate) fn finish(mut self) {
        self.coordinator.finish_ui_action();
        self.finished = true;
    }
}

impl Drop for UiActionGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.coordinator.finish_ui_action();
        self.coordinator.request_drain();
    }
}

/// Per-instance coordinator over one [`UiRenderScheduler`], contribution claims
/// and the asynchronous render drain signals.
pub(crate) struct UiCoordinator {
    instance_id: AppInstanceId,
    scheduler: Arc<UiRenderScheduler>,
    assets: Arc<UiAssetStore>,
    claims: Mutex<ClaimState>,
    closed: AtomicBool,
    /// Serialises local asset registration against activation release and
    /// instance close so a liveness check and the asset insertion cannot
    /// interleave with generation revocation.
    asset_lifecycle: Mutex<()>,
    /// Number of UI action callbacks currently executing on realm threads.
    active_actions: AtomicUsize,
    render_notify: Arc<Notify>,
    render_settled: watch::Sender<u64>,
    render_shutdown: watch::Sender<bool>,
    stop_watch: watch::Sender<bool>,
}

impl UiCoordinator {
    /// Creates an empty coordinator for one app instance.
    pub(crate) fn new(instance_id: AppInstanceId) -> Self {
        let scheduler = Arc::new(UiRenderScheduler::new_coordinated(instance_id.clone()));
        let (render_settled, _receiver) = watch::channel(0);
        let (render_shutdown, _receiver) = watch::channel(false);
        let (stop_watch, _receiver) = watch::channel(false);
        Self {
            instance_id,
            scheduler,
            assets: Arc::new(UiAssetStore::new()),
            claims: Mutex::new(ClaimState::default()),
            closed: AtomicBool::new(false),
            asset_lifecycle: Mutex::new(()),
            active_actions: AtomicUsize::new(0),
            render_notify: Arc::new(Notify::new()),
            render_settled,
            render_shutdown,
            stop_watch,
        }
    }

    /// Returns the coordinator's single render scheduler and store.
    pub(crate) fn scheduler(&self) -> &Arc<UiRenderScheduler> {
        &self.scheduler
    }

    /// Returns the `ui/v1` tree limits used when validating Lua view trees.
    pub(crate) fn limits(&self) -> UiLimits {
        UiLimits::default()
    }

    /// Returns the live local UI asset store of this app instance.
    pub(crate) fn assets(&self) -> &Arc<UiAssetStore> {
        &self.assets
    }

    /// Registers one local UI asset after revalidating its activation while
    /// holding the asset lifecycle lock.
    ///
    /// The `resolve` callback must not call back into this coordinator. While
    /// the lock is held a concurrent activation release or instance close
    /// cannot interleave between the liveness validation and the insertion:
    /// either this registration observes the released or stopped state and
    /// fails without inserting, or the release or close waits for the lock and
    /// then revokes the inserted generation asset. Invalid pixels, duplicate
    /// names, invalid names and capacity limits still fail closed inside the
    /// asset store without leaking live capacity.
    pub(crate) fn register_asset(
        &self,
        name: &str,
        pixels: UiAssetPixels,
        resolve: impl FnOnce() -> Result<(ScopeId, PluginId, Generation), RuntimeError>,
    ) -> Result<UiAssetId, RuntimeError> {
        let _lifecycle = lock(&self.asset_lifecycle);
        if self.closed.load(Ordering::Acquire) {
            return Err(self.stopped_error());
        }
        let (scope_id, plugin_id, generation) = resolve()?;
        self.assets.register(
            &self.instance_id,
            scope_id,
            &plugin_id,
            generation,
            name,
            pixels,
        )
    }

    /// Revokes every local asset owned by one plugin while serialising with
    /// in-flight atomic registrations.
    pub(crate) fn revoke_plugin_assets(&self, plugin_id: &PluginId) {
        let _lifecycle = lock(&self.asset_lifecycle);
        self.assets.revoke_plugin(plugin_id);
    }

    /// Clears every local asset of this instance while serialising with
    /// in-flight atomic registrations.
    pub(crate) fn clear_assets(&self) {
        let _lifecycle = lock(&self.asset_lifecycle);
        self.assets.clear();
    }

    /// Claims the view contributions of one package activation.
    ///
    /// The slot policy and contribution uniqueness checks run atomically before
    /// any claim is recorded. Each view also records the action names its
    /// activation declared so a rendered tree cannot reference an undeclared
    /// action. A rejected activation observes no partial claim.
    ///
    /// A replacement generation of a plugin that already owns an instance
    /// contribution stages its claims in a separate replacement table: the old
    /// generation keeps its committed claims, targets and trees until the
    /// replacement commits, so a failed reload rolls back without disturbing
    /// the serving generation. The activation handle records commit state so a
    /// staged generation that never published can never be promoted.
    pub(crate) fn claim_activation(&self, request: ClaimActivation<'_>) -> Result<(), KernelError> {
        let ClaimActivation {
            plugin_id,
            generation,
            scope_id,
            activation,
            role,
            views,
            actions,
        } = request;
        let mut claims = lock(&self.claims);
        if self.closed.load(Ordering::Acquire) {
            return Err(adapter_error(
                UI_INSTANCE_CLOSED_CODE,
                format!(
                    "app instance {} has stopped and cannot claim UI contributions",
                    self.instance_id
                ),
            ));
        }
        if let Some(staged) = claims.staged_generations.get(plugin_id) {
            if staged.generation != generation {
                return Err(adapter_error(
                    UI_ACTIVATION_STAGED_CODE,
                    format!(
                        "plugin {plugin_id} already has a staged UI activation generation {}",
                        staged.generation
                    ),
                ));
            }
        }
        let mut pending = Vec::with_capacity(views.len());
        let mut replacements = Vec::new();
        for view in views {
            if view.id.is_empty() || view.id.len() > 128 {
                return Err(adapter_error(
                    UI_VIEW_INVALID_CODE,
                    "a view id must contain between one and 128 bytes",
                ));
            }
            let slot = UiSlot::from_name(&view.slot).ok_or_else(|| {
                adapter_error(
                    UI_VIEW_INVALID_CODE,
                    format!(
                        "the view `{}` declares unknown slot `{}`",
                        view.id, view.slot
                    ),
                )
            })?;
            if !role.allows_slot(slot) {
                return Err(adapter_error(
                    UI_SLOT_UNAUTHORIZED_CODE,
                    format!(
                        "private plugin {} may not contribute view `{}` to slot `{}`",
                        plugin_id, view.id, slot
                    ),
                ));
            }
            let contribution_id = UiContributionId::from(view.id.as_str());
            if pending
                .iter()
                .chain(replacements.iter())
                .any(|entry: &ClaimedView| entry.contribution_id == contribution_id)
            {
                return Err(adapter_error(
                    UI_CONTRIBUTION_DUPLICATE_CODE,
                    format!(
                        "plugin {plugin_id} declared the UI contribution `{contribution_id}` more than once"
                    ),
                ));
            }
            let declared_actions = actions
                .iter()
                .filter(|action| action.view_id == view.id)
                .map(|action| action.name.clone())
                .collect();
            let claim = ClaimedView {
                contribution_id: contribution_id.clone(),
                view_id: view.id.clone(),
                slot,
                title: view.title.clone(),
                declared_actions,
                plugin_id: plugin_id.clone(),
                generation,
                scope_id,
                committed: false,
            };
            if let Some(existing) = claims.claims.get(&contribution_id) {
                if existing.plugin_id == *plugin_id && existing.generation != generation {
                    if let Some(staged) = claims.replacements.get(&contribution_id) {
                        return Err(adapter_error(
                            UI_CONTRIBUTION_DUPLICATE_CODE,
                            format!(
                                "the UI contribution `{}` already has a staged replacement from plugin {} generation {}",
                                contribution_id, staged.plugin_id, staged.generation
                            ),
                        ));
                    }
                    replacements.push(claim);
                } else {
                    return Err(adapter_error(
                        UI_CONTRIBUTION_DUPLICATE_CODE,
                        format!(
                            "the UI contribution `{}` is already claimed by plugin {} generation {}",
                            contribution_id, existing.plugin_id, existing.generation
                        ),
                    ));
                }
            } else if let Some(staged) = claims.replacements.get(&contribution_id) {
                return Err(adapter_error(
                    UI_CONTRIBUTION_DUPLICATE_CODE,
                    format!(
                        "the UI contribution `{}` is already staged by plugin {} generation {}",
                        contribution_id, staged.plugin_id, staged.generation
                    ),
                ));
            } else {
                pending.push(claim);
            }
        }
        for entry in pending {
            let _previous = claims.claims.insert(entry.contribution_id.clone(), entry);
        }
        for entry in replacements {
            let _previous = claims
                .replacements
                .insert(entry.contribution_id.clone(), entry);
        }
        let _previous = claims.staged_generations.insert(
            plugin_id.clone(),
            StagedGeneration {
                generation,
                activation,
            },
        );
        Ok(())
    }

    /// Promotes every pending claim to a committed render target and schedules
    /// its initial render.
    ///
    /// This is the initial app start path: every mounted activation claims its
    /// contributions before the runtime commits them all together. Returns the
    /// activity epoch that a caller waits on to observe the initial render
    /// drain.
    pub(crate) fn commit_claims(&self) -> u64 {
        let mut claims = lock(&self.claims);
        if self.closed.load(Ordering::Acquire) {
            return self.scheduler.activity_epoch();
        }
        let pending: Vec<UiContributionId> = claims
            .claims
            .iter()
            .filter_map(|(id, claim)| (!claim.committed).then_some(id.clone()))
            .collect();
        for contribution_id in pending {
            let Some(claim) = claims.claims.remove(&contribution_id) else {
                continue;
            };
            self.promote_claim(&mut claims, claim);
        }
        claims.staged_generations.clear();
        drop(claims);
        self.scheduler.activity_epoch()
    }

    /// Releases every claim and committed contribution owned by one activation.
    ///
    /// This runs from the activation's synchronous effect revoke callback, so
    /// it must stay non-blocking. A released generation that a live staged
    /// replacement superseded commits that replacement atomically instead of
    /// dropping the plugin's views: superseded contributions keep serving the
    /// last committed tree until the new generation's render publishes, while
    /// contributions the replacement no longer declares are removed and old
    /// generation assets, action bindings, tokens and callbacks stop being
    /// reachable immediately. In particular the superseded generation's
    /// bindings are revoked from the action binding table on release rather
    /// than waiting for the replacement render to replace them. A released
    /// staged generation rolls back only its own staged entries, so a failed
    /// reload leaves the previous generation's claims, targets, trees, tokens
    /// and assets exactly as they were.
    pub(crate) fn release_activation(&self, plugin_id: &PluginId, generation: Generation) {
        if self.closed.load(Ordering::Acquire) {
            let mut claims = lock(&self.claims);
            remove_generation_entries(&mut claims, plugin_id, generation);
            if claims
                .staged_generations
                .get(plugin_id)
                .is_some_and(|staged| staged.generation == generation)
            {
                let _removed = claims.staged_generations.remove(plugin_id);
            }
            drop(claims);
            self.revoke_generation_surfaces(plugin_id, generation);
            return;
        }

        let staged = lock(&self.claims)
            .staged_generations
            .get(plugin_id)
            .cloned();
        match staged {
            Some(staged) if staged.generation == generation => {
                let mut claims = lock(&self.claims);
                let _removed = claims.staged_generations.remove(plugin_id);
                remove_generation_entries(&mut claims, plugin_id, generation);
                drop(claims);
                self.revoke_generation_surfaces(plugin_id, generation);
                return;
            }
            Some(staged) if staged.is_live() => {
                let mut claims = lock(&self.claims);
                let _removed = claims.staged_generations.remove(plugin_id);
                let mut staged_entries: BTreeMap<UiContributionId, ClaimedView> = BTreeMap::new();
                let new_only: Vec<UiContributionId> = claims
                    .claims
                    .iter()
                    .filter_map(|(id, claim)| {
                        (claim.plugin_id == *plugin_id && claim.generation == staged.generation)
                            .then_some(id.clone())
                    })
                    .collect();
                for id in new_only {
                    if let Some(claim) = claims.claims.remove(&id) {
                        let _previous = staged_entries.insert(id, claim);
                    }
                }
                let replacements: Vec<UiContributionId> = claims
                    .replacements
                    .iter()
                    .filter_map(|(id, claim)| {
                        (claim.plugin_id == *plugin_id && claim.generation == staged.generation)
                            .then_some(id.clone())
                    })
                    .collect();
                for id in replacements {
                    if let Some(claim) = claims.replacements.remove(&id) {
                        let _previous = staged_entries.insert(id, claim);
                    }
                }
                claims
                    .replacements
                    .retain(|_, claim| claim.plugin_id != *plugin_id);
                let old_ids: Vec<UiContributionId> = claims
                    .claims
                    .iter()
                    .filter_map(|(id, claim)| (claim.plugin_id == *plugin_id).then_some(id.clone()))
                    .collect();
                for id in old_ids {
                    let _removed_claim = claims.claims.remove(&id);
                    if !staged_entries.contains_key(&id) {
                        let _removed_target = claims.targets.remove(&id);
                        let _removed_revision = self.scheduler.remove_view(&id);
                    }
                }
                for (id, claim) in staged_entries {
                    let _previous_target = claims.targets.remove(&id);
                    self.promote_claim(&mut claims, claim);
                }
                drop(claims);
                self.revoke_generation_surfaces(plugin_id, generation);
                return;
            }
            Some(staged) => {
                let mut claims = lock(&self.claims);
                let _removed = claims.staged_generations.remove(plugin_id);
                let staged_ids: Vec<UiContributionId> = claims
                    .claims
                    .iter()
                    .filter_map(|(id, claim)| {
                        (claim.plugin_id == *plugin_id && claim.generation == staged.generation)
                            .then_some(id.clone())
                    })
                    .collect();
                for id in staged_ids {
                    let _removed_claim = claims.claims.remove(&id);
                }
                claims.replacements.retain(|_, claim| {
                    !(claim.plugin_id == *plugin_id && claim.generation == staged.generation)
                });
            }
            None => {}
        }

        let released: Vec<UiContributionId> = {
            let mut claims = lock(&self.claims);
            let ids: Vec<UiContributionId> = claims
                .claims
                .iter()
                .filter_map(|(id, claim)| {
                    (claim.plugin_id == *plugin_id && claim.generation == generation)
                        .then_some(id.clone())
                })
                .collect();
            for id in &ids {
                let _removed_claim = claims.claims.remove(id);
                let _removed_target = claims.targets.remove(id);
            }
            claims.replacements.retain(|_, claim| {
                !(claim.plugin_id == *plugin_id && claim.generation == generation)
            });
            if claims
                .staged_generations
                .get(plugin_id)
                .is_some_and(|staged| staged.generation == generation)
            {
                let _removed = claims.staged_generations.remove(plugin_id);
            }
            ids
        };
        self.revoke_generation_surfaces(plugin_id, generation);
        for id in released {
            let _revision = self.scheduler.remove_view(&id);
        }
    }

    /// Revokes the local assets and action bindings of one released activation
    /// generation immediately.
    fn revoke_generation_surfaces(&self, plugin_id: &PluginId, generation: Generation) {
        {
            let _lifecycle = lock(&self.asset_lifecycle);
            self.assets.revoke_plugin_generation(plugin_id, generation);
        }
        let _revoked = self
            .scheduler
            .revoke_activation_bindings(plugin_id, generation);
    }

    /// Registers one claim as a committed render target and schedules its
    /// initial render.
    fn promote_claim(&self, claims: &mut ClaimState, mut claim: ClaimedView) {
        claim.committed = true;
        let contribution_id = claim.contribution_id.clone();
        let registration =
            UiViewRegistration::new(contribution_id.clone(), claim.slot, claim.title.clone());
        let issuer = UiActionIssuer::new(
            claim.scope_id,
            claim.plugin_id.clone(),
            claim.generation,
            claim.declared_actions.clone(),
        );
        let _generation = self
            .scheduler
            .register_coordinated_view(registration, issuer);
        let target = UiViewTarget {
            view_id: claim.view_id.clone(),
            slot: claim.slot,
            plugin_id: claim.plugin_id.clone(),
            generation: claim.generation,
        };
        let _previous = claims.targets.insert(contribution_id.clone(), target);
        let _previous = claims.claims.insert(contribution_id, claim);
    }

    /// Returns the committed render target of one contribution.
    pub(crate) fn target(&self, contribution_id: &UiContributionId) -> Option<UiViewTarget> {
        lock(&self.claims).targets.get(contribution_id).cloned()
    }

    /// Marks one view dirty from a Lua callback and wakes the render task.
    ///
    /// The caller's plugin identity must own the view. An unknown view or a
    /// view owned by another plugin is rejected with
    /// [`LuaHostErrorCode::UiViewNotFound`] rather than silently ignored.
    pub(crate) fn mark_dirty_from_lua(
        &self,
        view_id: &str,
        plugin_id: &str,
    ) -> Result<(), LuaHostError> {
        let contribution_id = UiContributionId::from(view_id);
        let owned = {
            let claims = lock(&self.claims);
            match claims.targets.get(&contribution_id) {
                Some(target) => target.plugin_id.as_str() == plugin_id,
                None => false,
            }
        };
        if !owned {
            return Err(LuaHostError::new(
                LuaHostErrorCode::UiViewNotFound,
                format!(
                    "the app instance {} has no view `{view_id}` owned by plugin `{plugin_id}`",
                    self.instance_id
                ),
            ));
        }
        if self.scheduler.mark_dirty_epoch(&contribution_id).is_none() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::UiViewNotFound,
                format!(
                    "the view `{view_id}` is no longer registered in app instance {}",
                    self.instance_id
                ),
            ));
        }
        if self.active_actions.load(Ordering::Acquire) == 0 {
            self.render_notify.notify_one();
        }
        Ok(())
    }

    /// Marks the start of one authorized UI action callback and returns a
    /// drop guard that restores the active count even when the action future
    /// is cancelled or dropped.
    ///
    /// While an action runs, Lua invalidations still mark the view dirty but
    /// defer their render wake so the action's own post-callback trigger
    /// coalesces with them into a single publish instead of racing a render
    /// between the invalidation and the action completion.
    pub(crate) fn begin_ui_action(self: &Arc<Self>) -> UiActionGuard {
        let _previous = self.active_actions.fetch_add(1, Ordering::AcqRel);
        UiActionGuard {
            coordinator: Arc::clone(self),
            finished: false,
        }
    }

    fn finish_ui_action(&self) {
        let _previous = self.active_actions.fetch_sub(1, Ordering::AcqRel);
    }

    /// Marks one view dirty for an internal trigger and wakes the render task.
    ///
    /// Returns the new activity epoch when the view is registered, or `None`
    /// when it has been removed.
    pub(crate) fn mark_dirty_and_notify(&self, contribution_id: &UiContributionId) -> Option<u64> {
        let epoch = self.scheduler.mark_dirty_epoch(contribution_id)?;
        self.render_notify.notify_one();
        Some(epoch)
    }

    /// Wakes the render task without changing schedule state.
    pub(crate) fn request_drain(&self) {
        self.render_notify.notify_one();
    }

    /// Returns a clone of the render wake notifier for the instance task.
    pub(crate) fn render_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.render_notify)
    }

    /// Subscribes to the render task shutdown signal.
    pub(crate) fn subscribe_render_shutdown(&self) -> watch::Receiver<bool> {
        self.render_shutdown.subscribe()
    }

    /// Records the settled activity epoch observed by the render task.
    pub(crate) fn settle_render_epoch(&self, epoch: u64) {
        let _modified = self.render_settled.send_if_modified(|latest| {
            if epoch > *latest {
                *latest = epoch;
                true
            } else {
                false
            }
        });
    }

    /// Waits until the render task has settled every invalidation up to
    /// `epoch`.
    ///
    /// The render task settles an epoch after it observes no in-flight or
    /// runnable render. A failed generation is settled too: it is no longer
    /// runnable and its diagnostic is already recorded. Stopping the instance
    /// wakes the wait with `INSTANCE_STOPPED` instead of hanging.
    pub(crate) async fn wait_settled(&self, epoch: u64) -> Result<(), RuntimeError> {
        let mut settled = self.render_settled.subscribe();
        let mut stopped = self.stop_watch.subscribe();
        loop {
            if *stopped.borrow() {
                return Err(self.stopped_error());
            }
            if *settled.borrow_and_update() >= epoch {
                return Ok(());
            }
            tokio::select! {
                changed = settled.changed() => {
                    if changed.is_err() {
                        return Err(self.stopped_error());
                    }
                }
                changed = stopped.changed() => {
                    if changed.is_err() || *stopped.borrow() {
                        return Err(self.stopped_error());
                    }
                }
            }
        }
    }

    /// Subscribes to the committed snapshot revision channel.
    pub(crate) fn subscribe_revision(&self) -> watch::Receiver<u64> {
        self.scheduler.subscribe_revision()
    }

    /// Returns an owned snapshot of the committed views.
    pub(crate) fn snapshot(&self) -> UiSnapshot {
        self.scheduler.snapshot()
    }

    /// Authorizes an opaque action token against the committed revision.
    pub(crate) fn authorize_action(
        &self,
        token: UiActionToken,
    ) -> Result<UiActionBinding, RuntimeError> {
        self.scheduler.authorize_action(token)
    }

    /// Returns whether the instance's binding table holds `token`.
    pub(crate) fn contains_action_token(&self, token: UiActionToken) -> bool {
        self.scheduler.contains_action_token(token)
    }

    /// Stops the render task, clears every claim and committed view, revokes
    /// every action token and wakes snapshot waiters.
    ///
    /// The store clear advances the revision when it had committed views.
    /// Stopping an instance whose store was already empty still wakes parked
    /// waiters without advancing the revision so they report
    /// `INSTANCE_STOPPED`.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.stop_watch.send_replace(true);
        let _ = self.render_shutdown.send_replace(true);
        self.render_notify.notify_one();
        {
            let mut claims = lock(&self.claims);
            claims.claims.clear();
            claims.replacements.clear();
            claims.targets.clear();
            claims.staged_generations.clear();
        }
        {
            let _lifecycle = lock(&self.asset_lifecycle);
            self.assets.clear();
        }
        let revision = self.scheduler.clear();
        if revision.is_none() {
            self.scheduler.wake_revision_waiters();
        }
    }

    /// Returns a watch sender that marks an instance stopped for waiters.
    #[cfg(test)]
    pub(crate) fn subscribe_render_settled_for_test(&self) -> watch::Receiver<u64> {
        self.render_settled.subscribe()
    }

    fn stopped_error(&self) -> RuntimeError {
        RuntimeError::new(
            RuntimeErrorCode::InstanceStopped,
            format!("app instance {} has stopped", self.instance_id),
        )
    }
}

fn remove_generation_entries(
    claims: &mut ClaimState,
    plugin_id: &PluginId,
    generation: Generation,
) {
    claims
        .claims
        .retain(|_, claim| !(claim.plugin_id == *plugin_id && claim.generation == generation));
    claims
        .replacements
        .retain(|_, claim| !(claim.plugin_id == *plugin_id && claim.generation == generation));
}

fn adapter_error(code: &'static str, message: impl Into<String>) -> KernelError {
    KernelError::adapter_failed(RUNTIME_UI_ADAPTER, code, message)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use freya_kernel::{Kernel, ScopeVisibility};
    use freya_lua_host::LuaUiActionRegistration;

    use super::*;

    fn scope_id() -> ScopeId {
        let kernel = Kernel::new();
        match kernel.scope().create_child(ScopeVisibility::Inherit) {
            Ok(scope) => scope.id(),
            Err(error) => panic!("create test scope: {error}"),
        }
    }

    fn view(id: &str, slot: &str) -> LuaViewRegistration {
        LuaViewRegistration {
            id: id.to_owned(),
            slot: slot.to_owned(),
            title: None,
            callback: 1,
        }
    }

    fn action(view_id: &str, name: &str) -> LuaUiActionRegistration {
        LuaUiActionRegistration {
            view_id: view_id.to_owned(),
            name: name.to_owned(),
            callback: 2,
        }
    }

    fn claim(
        coordinator: &UiCoordinator,
        plugin: &PluginId,
        generation: Generation,
        scope: ScopeId,
        views: &[LuaViewRegistration],
        actions: &[LuaUiActionRegistration],
    ) -> Result<(), KernelError> {
        coordinator.claim_activation(ClaimActivation {
            plugin_id: plugin,
            generation,
            scope_id: scope,
            activation: None,
            role: LuaPackageRole::App,
            views,
            actions,
        })
    }

    fn committed_coordinator(
        plugin: &PluginId,
        generation: Generation,
        views: &[LuaViewRegistration],
        actions: &[LuaUiActionRegistration],
    ) -> UiCoordinator {
        let coordinator = UiCoordinator::new(AppInstanceId::from_name(
            freya_kernel::KernelName::from_string("freya.instance.coordinator.test".to_owned()),
        ));
        let scope = scope_id();
        if let Err(error) = claim(&coordinator, plugin, generation, scope, views, actions) {
            panic!("claim activation: {error}");
        }
        let _epoch = coordinator.commit_claims();
        coordinator
    }

    #[test]
    fn a_staged_replacement_keeps_the_committed_target_until_the_old_generation_releases() {
        let plugin = PluginId::new("lua.ui.replace");
        let first = Generation::allocate();
        let second = Generation::allocate();
        let coordinator = committed_coordinator(
            &plugin,
            first,
            &[view("main", "main")],
            &[action("main", "go")],
        );
        assert_eq!(
            coordinator
                .target(&UiContributionId::from("main"))
                .map(|target| target.generation()),
            Some(first)
        );

        let scope = scope_id();
        if let Err(error) = claim(
            &coordinator,
            &plugin,
            second,
            scope,
            &[view("main", "main")],
            &[action("main", "run")],
        ) {
            panic!("stage replacement: {error}");
        }
        assert_eq!(
            coordinator
                .target(&UiContributionId::from("main"))
                .map(|target| target.generation()),
            Some(first),
            "staging must not replace the serving target before the old generation releases"
        );

        coordinator.release_activation(&plugin, second);
        assert_eq!(
            coordinator
                .target(&UiContributionId::from("main"))
                .map(|target| target.generation()),
            Some(first),
            "rolling back a staged generation must leave the old target intact"
        );
        assert!(coordinator
            .scheduler()
            .is_dirty(&UiContributionId::from("main")));

        if let Err(error) = claim(
            &coordinator,
            &plugin,
            second,
            scope,
            &[view("main", "main")],
            &[action("main", "run")],
        ) {
            panic!("restage replacement: {error}");
        }
        coordinator.release_activation(&plugin, first);
        assert_eq!(
            coordinator
                .target(&UiContributionId::from("main"))
                .map(|target| target.generation()),
            Some(second),
            "releasing the old generation commits the live staged replacement"
        );
        coordinator.release_activation(&plugin, first);
        assert_eq!(
            coordinator
                .target(&UiContributionId::from("main"))
                .map(|target| target.generation()),
            Some(second),
            "a repeated old-generation release must not remove the committed replacement"
        );
        coordinator.release_activation(&plugin, second);
        assert!(coordinator
            .target(&UiContributionId::from("main"))
            .is_none());
    }

    #[test]
    fn a_replacement_that_drops_a_contribution_removes_only_the_dropped_view() {
        let plugin = PluginId::new("lua.ui.drop");
        let first = Generation::allocate();
        let second = Generation::allocate();
        let coordinator = committed_coordinator(
            &plugin,
            first,
            &[view("app.main", "main"), view("app.status", "status")],
            &[],
        );
        let scope = scope_id();
        if let Err(error) = claim(
            &coordinator,
            &plugin,
            second,
            scope,
            &[view("app.main", "main")],
            &[],
        ) {
            panic!("stage reduced replacement: {error}");
        }
        coordinator.release_activation(&plugin, first);
        assert_eq!(
            coordinator
                .target(&UiContributionId::from("app.main"))
                .map(|target| target.generation()),
            Some(second)
        );
        assert!(coordinator
            .target(&UiContributionId::from("app.status"))
            .is_none());
        assert!(coordinator
            .scheduler()
            .mark_dirty_epoch(&UiContributionId::from("app.status"))
            .is_none());
        assert!(coordinator
            .scheduler()
            .is_dirty(&UiContributionId::from("app.main")));
    }

    #[test]
    fn a_rejected_replacement_claim_leaves_the_serving_claims_and_staged_rollback_clean() {
        let plugin = PluginId::new("lua.ui.atomic");
        let first = Generation::allocate();
        let second = Generation::allocate();
        let coordinator = committed_coordinator(&plugin, first, &[view("app.main", "main")], &[]);
        let scope = scope_id();
        let error = match claim(
            &coordinator,
            &plugin,
            second,
            scope,
            &[view("app.main", "main"), view("app.main", "main")],
            &[],
        ) {
            Ok(_) => panic!("a duplicate contribution batch must be rejected"),
            Err(error) => error,
        };
        assert!(error.to_string().contains(UI_CONTRIBUTION_DUPLICATE_CODE));
        assert_eq!(
            coordinator
                .target(&UiContributionId::from("app.main"))
                .map(|target| target.generation()),
            Some(first),
            "a rejected claim must not touch the committed target"
        );
        coordinator.release_activation(&plugin, second);
        assert_eq!(
            coordinator
                .target(&UiContributionId::from("app.main"))
                .map(|target| target.generation()),
            Some(first)
        );
    }

    #[test]
    fn closing_the_coordinator_rejects_late_claims_and_clears_staged_replacements() {
        let plugin = PluginId::new("lua.ui.closed");
        let first = Generation::allocate();
        let second = Generation::allocate();
        let coordinator = committed_coordinator(&plugin, first, &[view("app.main", "main")], &[]);
        let scope = scope_id();
        if let Err(error) = claim(
            &coordinator,
            &plugin,
            second,
            scope,
            &[view("app.main", "main")],
            &[],
        ) {
            panic!("stage replacement: {error}");
        }
        coordinator.close();
        let error = match claim(
            &coordinator,
            &plugin,
            Generation::allocate(),
            scope,
            &[view("late.main", "main")],
            &[],
        ) {
            Ok(_) => panic!("a closed coordinator must reject late claims"),
            Err(error) => error,
        };
        assert!(error.to_string().contains(UI_INSTANCE_CLOSED_CODE));
        coordinator.release_activation(&plugin, first);
        assert!(coordinator
            .target(&UiContributionId::from("app.main"))
            .is_none());
    }

    #[test]
    fn releasing_a_superseded_generation_revokes_its_bindings_before_the_replacement_renders() {
        let plugin = PluginId::new("lua.ui.release.bindings");
        let first = Generation::allocate();
        let second = Generation::allocate();
        let coordinator = committed_coordinator(
            &plugin,
            first,
            &[view("main", "main")],
            &[action("main", "go")],
        );
        let scope = scope_id();
        let contribution = UiContributionId::from("main");
        let revision = coordinator.scheduler().revision();
        let token = coordinator.scheduler().with_bindings_for_test(|bindings| {
            bindings.issue(UiActionBinding::new(
                coordinator.instance_id.clone(),
                scope,
                plugin.clone(),
                first,
                contribution.clone(),
                "go",
                revision,
            ))
        });
        assert!(coordinator.scheduler().contains_action_token(token));
        assert!(coordinator.scheduler().authorize_action(token).is_ok());

        if let Err(error) = claim(
            &coordinator,
            &plugin,
            second,
            scope,
            &[view("main", "main")],
            &[action("main", "run")],
        ) {
            panic!("stage replacement: {error}");
        }
        assert!(
            coordinator.scheduler().contains_action_token(token),
            "staging alone must not revoke the serving generation's bindings"
        );

        coordinator.release_activation(&plugin, first);
        assert!(
            !coordinator.scheduler().contains_action_token(token),
            "the binding table must revoke old-generation bindings on release before the new render publishes"
        );
        match coordinator.scheduler().authorize_action(token) {
            Ok(binding) => panic!(
                "an old-generation binding must not authorize after release: {}",
                binding.action()
            ),
            Err(error) => assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected),
        }
        assert_eq!(
            coordinator
                .target(&contribution)
                .map(|target| target.generation()),
            Some(second),
            "the replacement target is committed without having rendered yet"
        );
        assert_eq!(
            coordinator.scheduler().revision(),
            revision,
            "no replacement render has published yet"
        );
    }

    #[test]
    fn asset_registration_is_serialised_with_activation_release_and_leaves_no_stale_entry() {
        let coordinator = Arc::new(UiCoordinator::new(AppInstanceId::from_name(
            freya_kernel::KernelName::from_string("freya.instance.coordinator.assets".to_owned()),
        )));
        let plugin = PluginId::new("lua.ui.asset.race");
        let generation = Generation::allocate();
        let scope = scope_id();
        let pixels = match UiAssetPixels::from_rgba(1, 1, vec![1, 2, 3, 4]) {
            Ok(pixels) => pixels,
            Err(error) => panic!("valid pixels: {error}"),
        };
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let registering = {
            let coordinator = Arc::clone(&coordinator);
            let plugin = plugin.clone();
            std::thread::spawn(move || {
                coordinator.register_asset("race", pixels, move || {
                    let _sent = entered_tx.send(());
                    let _ = proceed_rx.recv_timeout(std::time::Duration::from_secs(5));
                    Ok((scope, plugin, generation))
                })
            })
        };
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_else(|error| panic!("registration did not reach validation: {error}"));
        assert!(
            coordinator.asset_lifecycle.try_lock().is_err(),
            "registration must hold the lifecycle lock while revalidating"
        );
        let releasing = {
            let coordinator = Arc::clone(&coordinator);
            let plugin = plugin.clone();
            std::thread::spawn(move || coordinator.release_activation(&plugin, generation))
        };
        let _sent = proceed_tx.send(());
        match registering.join() {
            Ok(Ok(_id)) => {}
            Ok(Err(error)) => panic!("registration failed: {error}"),
            Err(_) => panic!("registration thread panicked"),
        }
        if releasing.join().is_err() {
            panic!("release thread panicked");
        }
        assert!(
            coordinator
                .assets()
                .resolve_name(&coordinator.instance_id, scope, &plugin, generation, "race")
                .is_none(),
            "a release that races registration must revoke the inserted generation asset"
        );
    }

    #[test]
    fn dropping_a_ui_action_guard_restores_the_active_action_count() {
        let coordinator = Arc::new(UiCoordinator::new(AppInstanceId::from_name(
            freya_kernel::KernelName::from_string(
                "freya.instance.coordinator.action-guard".to_owned(),
            ),
        )));
        assert_eq!(coordinator.active_actions.load(Ordering::Acquire), 0);
        let guard = coordinator.begin_ui_action();
        assert_eq!(coordinator.active_actions.load(Ordering::Acquire), 1);
        drop(guard);
        assert_eq!(
            coordinator.active_actions.load(Ordering::Acquire),
            0,
            "a dropped action future must not leak the active-action count"
        );
        let guard = coordinator.begin_ui_action();
        guard.finish();
        assert_eq!(coordinator.active_actions.load(Ordering::Acquire), 0);
    }

    #[test]
    fn plugin_and_instance_asset_revocations_serialise_with_atomic_registration() {
        for clear_all in [false, true] {
            let coordinator = Arc::new(UiCoordinator::new(AppInstanceId::from_name(
                freya_kernel::KernelName::from_string(
                    "freya.instance.coordinator.asset-revoke-race".to_owned(),
                ),
            )));
            let plugin = PluginId::new("lua.ui.asset.revoke-race");
            let generation = Generation::allocate();
            let scope = scope_id();
            let pixels = match UiAssetPixels::from_rgba(1, 1, vec![5, 6, 7, 8]) {
                Ok(pixels) => pixels,
                Err(error) => panic!("valid pixels: {error}"),
            };
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
            let registering = {
                let coordinator = Arc::clone(&coordinator);
                let plugin = plugin.clone();
                std::thread::spawn(move || {
                    coordinator.register_asset("race", pixels, move || {
                        let _sent = entered_tx.send(());
                        let _ = proceed_rx.recv_timeout(std::time::Duration::from_secs(5));
                        Ok((scope, plugin, generation))
                    })
                })
            };
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or_else(|error| panic!("registration did not reach validation: {error}"));
            assert!(
                coordinator.asset_lifecycle.try_lock().is_err(),
                "registration must hold the lifecycle lock while revalidating"
            );
            let revoking = {
                let coordinator = Arc::clone(&coordinator);
                let plugin = plugin.clone();
                std::thread::spawn(move || {
                    if clear_all {
                        coordinator.clear_assets();
                    } else {
                        coordinator.revoke_plugin_assets(&plugin);
                    }
                })
            };
            let _sent = proceed_tx.send(());
            match registering.join() {
                Ok(Ok(_id)) => {}
                Ok(Err(error)) => panic!("registration failed: {error}"),
                Err(_) => panic!("registration thread panicked"),
            }
            if revoking.join().is_err() {
                panic!("revocation thread panicked");
            }
            assert!(
                coordinator
                    .assets()
                    .resolve_name(&coordinator.instance_id, scope, &plugin, generation, "race")
                    .is_none(),
                "capability revocation that races registration must revoke the inserted asset"
            );
        }
    }

    #[test]
    fn failed_asset_lifecycle_validation_does_not_insert_or_leak_capacity() {
        let coordinator = UiCoordinator::new(AppInstanceId::from_name(
            freya_kernel::KernelName::from_string("freya.instance.coordinator.capacity".to_owned()),
        ));
        let plugin = PluginId::new("lua.ui.asset.capacity");
        let generation = Generation::allocate();
        let scope = scope_id();
        let pixels = match UiAssetPixels::from_rgba(1, 1, vec![9, 9, 9, 9]) {
            Ok(pixels) => pixels,
            Err(error) => panic!("valid pixels: {error}"),
        };
        for index in 0..=crate::ui::MAX_UI_ASSETS_PER_INSTANCE {
            let name = format!("rejected-{index}");
            match coordinator.register_asset(&name, pixels.clone(), || {
                Err(RuntimeError::new(
                    RuntimeErrorCode::CapabilityDenied,
                    "stale activation",
                ))
            }) {
                Ok(_) => panic!("a failed lifecycle validation must reject registration"),
                Err(error) => assert_eq!(error.code(), RuntimeErrorCode::CapabilityDenied),
            }
        }
        assert!(coordinator
            .assets()
            .resolve_name(
                &coordinator.instance_id,
                scope,
                &plugin,
                generation,
                "rejected-0"
            )
            .is_none());
        for index in 0..crate::ui::MAX_UI_ASSETS_PER_INSTANCE {
            let name = format!("live-{index}");
            let live_plugin = plugin.clone();
            match coordinator.register_asset(&name, pixels.clone(), move || {
                Ok((scope, live_plugin, generation))
            }) {
                Ok(_) => {}
                Err(error) => panic!(
                    "the full live capacity must remain available after rejected attempts: {error}"
                ),
            }
        }
    }
}
