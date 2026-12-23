//! Runtime-owned pending interaction table, requester handles and revocation.
//!
//! Every app instance owns one [`InteractionCoordinator`]. It is the single
//! authority table for that instance's pending interaction requests: it issues
//! process-wide unique non-zero opaque [`InteractionToken`] values and
//! [`InteractionRequestId`] values, enforces a bounded pending capacity,
//! resolves each token exactly once, and removes and wakes pending work when a
//! request is revoked or its run, plugin generation or app instance lifecycle
//! ends. The table is never exposed through `RuntimeHandle`; frontends receive
//! owned [`PendingInteraction`] views and the requester receives only an
//! [`InteractionHandle`] correlation handle that never carries the token.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use freya_kernel::{Generation, KernelName, PluginId, ScopeId};
use freya_lua_host::{HostValue, ValueLimits};
use tokio::sync::watch;

use crate::capability::CapabilitySubject;
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::{AppInstanceId, RunId};
use crate::interaction::protocol::{
    validate_interaction_payload, ApprovalDecision, InteractionPrompt, InteractionRequest,
    InteractionRequestId, InteractionResolution, InteractionToken, PendingInteraction,
    PendingInteractionSnapshot,
};

/// Default maximum number of pending interaction requests per app instance.
pub(crate) const DEFAULT_INTERACTION_CAPACITY: usize = 32;

/// Process-wide source of interaction request identities.
///
/// The counter starts at one so an identity is never zero, and it only moves
/// forward, so a retired identity is never allocated again.
static NEXT_INTERACTION_REQUEST: AtomicU64 = AtomicU64::new(1);

/// Process-wide source of opaque interaction tokens.
///
/// The counter starts at one so an issued token is never zero, and it only
/// moves forward, so a revoked or resolved token is never issued again.
static NEXT_INTERACTION_TOKEN: AtomicU64 = AtomicU64::new(1);

/// The single outcome observed by a requester waiting on one request.
#[derive(Clone, Debug)]
enum InteractionWaitOutcome {
    Pending,
    Resolved(InteractionResolution),
    Cancelled(RuntimeError),
}

struct PendingEntry {
    token: InteractionToken,
    request: InteractionRequest,
    outcome: watch::Sender<InteractionWaitOutcome>,
}

#[derive(Default)]
struct InteractionState {
    pending: BTreeMap<InteractionRequestId, PendingEntry>,
    by_token: BTreeMap<InteractionToken, InteractionRequestId>,
    /// Exact revoked activation generations per plugin. A late request open
    /// bound to one of these generations is rejected, so a delayed activation
    /// cannot register a request after its revocation effect ran. A failed
    /// staged reload rollback tombstones only its own generation and never
    /// affects the still-serving previous generation.
    revoked_generations: BTreeMap<PluginId, BTreeSet<Generation>>,
    latest_generations: BTreeMap<PluginId, Generation>,
    /// Monotonic revision advanced on every open, resolution, revocation and
    /// close so frontends wake without polling.
    revision: u64,
    closed: bool,
}

impl InteractionState {
    fn is_revoked(&self, plugin: &PluginId, generation: Generation) -> bool {
        self.revoked_generations
            .get(plugin)
            .is_some_and(|revoked| revoked.contains(&generation))
            || self
                .latest_generations
                .get(plugin)
                .is_some_and(|latest| generation < *latest)
    }

    fn note_live_generation(&mut self, plugin: &PluginId, generation: Generation) {
        let latest = self
            .latest_generations
            .entry(plugin.clone())
            .or_insert(generation);
        if generation > *latest {
            *latest = generation;
        }
        let cutoff = *latest;
        let empty = match self.revoked_generations.get_mut(plugin) {
            Some(revoked) => {
                revoked.retain(|revoked_generation| *revoked_generation >= cutoff);
                revoked.is_empty()
            }
            None => false,
        };
        if empty {
            let _removed = self.revoked_generations.remove(plugin);
        }
    }
}

/// The requester's one-shot handle for one pending interaction request.
///
/// A handle is created only by
/// [`RuntimeHandle::request_interaction`](crate::RuntimeHandle::request_interaction).
/// It carries the correlation [`InteractionRequestId`] but never the opaque
/// [`InteractionToken`]: a frontend obtains the token from a read-only
/// [`PendingInteraction`] view, so the requester cannot answer its own request
/// through the token path.
///
/// Awaiting [`InteractionHandle::wait`] consumes the handle and yields the
/// single [`InteractionResolution`], or a structured
/// [`RuntimeErrorCode::InteractionCancelled`] error when the request is revoked
/// or its run, plugin activation or app instance lifecycle ends before any
/// decision. A resolution recorded before the wait returns immediately without
/// polling. Dropping an unresolved handle revokes the pending request, so an
/// abandoned dialog leaves neither stale authority nor a leaked table entry.
pub struct InteractionHandle {
    request_id: InteractionRequestId,
    coordinator: Weak<InteractionCoordinator>,
    outcome: watch::Receiver<InteractionWaitOutcome>,
    armed: bool,
}

impl InteractionHandle {
    /// Returns the correlation identity of the pending request.
    pub const fn request_id(&self) -> InteractionRequestId {
        self.request_id
    }

    /// Waits for the single decision or structured cancellation.
    ///
    /// This consumes the handle. A decision resolved before this call returns
    /// immediately; a lifecycle revocation resolves the wait with
    /// [`RuntimeErrorCode::InteractionCancelled`] instead of leaving the
    /// requester parked. The wait parks on a watch signal without polling, and
    /// dropping the returned future drops the handle, revoking the request.
    pub async fn wait(mut self) -> Result<InteractionResolution, RuntimeError> {
        loop {
            let outcome = self.outcome.borrow_and_update().clone();
            match outcome {
                InteractionWaitOutcome::Pending => {
                    if self.outcome.changed().await.is_err() {
                        let outcome = self.outcome.borrow().clone();
                        return match outcome {
                            InteractionWaitOutcome::Resolved(resolution) => {
                                self.armed = false;
                                Ok(resolution)
                            }
                            InteractionWaitOutcome::Cancelled(error) => {
                                self.armed = false;
                                Err(error)
                            }
                            InteractionWaitOutcome::Pending => {
                                self.armed = false;
                                Err(interaction_cancelled(
                                    "the interaction request closed without a decision",
                                ))
                            }
                        };
                    }
                }
                InteractionWaitOutcome::Resolved(resolution) => {
                    self.armed = false;
                    return Ok(resolution);
                }
                InteractionWaitOutcome::Cancelled(error) => {
                    self.armed = false;
                    return Err(error);
                }
            }
        }
    }
}

impl Drop for InteractionHandle {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(coordinator) = self.coordinator.upgrade() {
            let _revoked = coordinator.revoke_request(
                &self.request_id,
                "the requester dropped the interaction handle",
            );
        }
    }
}

impl std::fmt::Debug for InteractionHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InteractionHandle")
            .field("request_id", &self.request_id)
            .finish_non_exhaustive()
    }
}

/// The runtime-owned pending interaction table for one app instance.
pub(crate) struct InteractionCoordinator {
    instance_id: AppInstanceId,
    app_id: KernelName,
    scope_id: ScopeId,
    capacity: usize,
    revision_changed: watch::Sender<u64>,
    state: Mutex<InteractionState>,
}

impl InteractionCoordinator {
    /// Creates an empty table for one app instance with a pending capacity.
    pub(crate) fn new(
        instance_id: AppInstanceId,
        app_id: KernelName,
        scope_id: ScopeId,
        capacity: usize,
    ) -> Self {
        let (revision_changed, _receiver) = watch::channel(0);
        Self {
            instance_id,
            app_id,
            scope_id,
            capacity,
            revision_changed,
            state: Mutex::new(InteractionState::default()),
        }
    }

    /// Advances the pending-table revision and wakes revision waiters.
    ///
    /// The caller holds the table lock, so revision assignment and pending
    /// table mutation are serialized; a waiter that observes the new revision
    /// always reads the matching pending entries.
    fn advance_revision(&self, state: &mut InteractionState) {
        state.revision = state.revision.saturating_add(1);
        let _previous = self.revision_changed.send_replace(state.revision);
    }

    /// Subscribes to the pending-table revision channel.
    pub(crate) fn subscribe_revision(&self) -> watch::Receiver<u64> {
        self.revision_changed.subscribe()
    }

    /// Returns an owned revisioned snapshot of the pending table.
    pub(crate) fn snapshot(&self) -> PendingInteractionSnapshot {
        let state = lock(&self.state);
        PendingInteractionSnapshot::new(
            self.instance_id.clone(),
            state.revision,
            state
                .pending
                .values()
                .map(|entry| PendingInteraction::new(entry.token, entry.request.clone()))
                .collect(),
        )
    }

    /// Registers one validated pending interaction request.
    ///
    /// The caller has already resolved `subject` and `run_id` from live
    /// runtime state. This method re-checks that the binding belongs to this
    /// instance's app package, instance and kernel scope, validates the prompt
    /// payload against `limits`, rejects a stopped instance, a revoked
    /// activation generation or a full pending table, and returns the
    /// requester's one-shot handle. A rejected request consumes no request id,
    /// token or capacity slot.
    pub(crate) fn open(
        self: &Arc<Self>,
        subject: CapabilitySubject,
        run_id: Option<RunId>,
        prompt: InteractionPrompt,
        limits: &ValueLimits,
    ) -> Result<InteractionHandle, RuntimeError> {
        validate_interaction_payload("interaction request payload", prompt.payload(), limits)?;
        if subject.instance_id() != &self.instance_id {
            return Err(interaction_rejected(format!(
                "the interaction subject instance {} does not match app instance {}",
                subject.instance_id(),
                self.instance_id
            )));
        }
        if subject.app_id() != &self.app_id {
            return Err(interaction_rejected(format!(
                "the interaction subject app {} does not match app instance {}",
                subject.app_id(),
                self.instance_id
            )));
        }
        if subject.scope_id() != self.scope_id {
            return Err(interaction_rejected(format!(
                "the interaction subject scope {} does not match app instance {}",
                subject.scope_id(),
                self.instance_id
            )));
        }
        let (kind, title, body, payload) = prompt.into_parts();
        let mut state = lock(&self.state);
        if state.closed {
            return Err(interaction_rejected(format!(
                "app instance {} has stopped and no longer accepts interaction requests",
                self.instance_id
            )));
        }
        if state.is_revoked(subject.plugin_id(), subject.generation()) {
            return Err(interaction_rejected(format!(
                "the activation of plugin {} generation {} has been revoked",
                subject.plugin_id(),
                subject.generation()
            )));
        }
        if state.pending.len() >= self.capacity {
            return Err(interaction_rejected(format!(
                "the pending interaction table for app instance {} is full at its capacity of {}",
                self.instance_id, self.capacity
            )));
        }
        state.note_live_generation(subject.plugin_id(), subject.generation());
        let request_id = allocate_request_id();
        let token = allocate_token();
        let request =
            InteractionRequest::new(request_id, kind, subject, run_id, title, body, payload);
        let (outcome, receiver) = watch::channel(InteractionWaitOutcome::Pending);
        let _previous_token = state.by_token.insert(token, request_id);
        let _previous = state.pending.insert(
            request_id,
            PendingEntry {
                token,
                request,
                outcome,
            },
        );
        self.advance_revision(&mut state);
        drop(state);
        Ok(InteractionHandle {
            request_id,
            coordinator: Arc::downgrade(self),
            outcome: receiver,
            armed: true,
        })
    }

    /// Returns owned read-only views of every pending request in id order.
    pub(crate) fn pending(&self) -> Vec<PendingInteraction> {
        let state = lock(&self.state);
        state
            .pending
            .values()
            .map(|entry| PendingInteraction::new(entry.token, entry.request.clone()))
            .collect()
    }

    /// Returns whether `token` is a live pending token in this table.
    pub(crate) fn contains_token(&self, token: InteractionToken) -> bool {
        lock(&self.state).by_token.contains_key(&token)
    }

    /// Returns whether `request_id` is a live pending request in this table.
    pub(crate) fn contains_request(&self, request_id: &InteractionRequestId) -> bool {
        lock(&self.state).pending.contains_key(request_id)
    }

    /// Returns the read-only view of one live pending token.
    pub(crate) fn pending_for_token(&self, token: InteractionToken) -> Option<PendingInteraction> {
        let state = lock(&self.state);
        let request_id = state.by_token.get(&token)?;
        let entry = state.pending.get(request_id)?;
        Some(PendingInteraction::new(entry.token, entry.request.clone()))
    }

    /// Resolves one pending token exactly once and wakes its requester.
    ///
    /// The runtime validates the pending binding against live instance, plugin
    /// generation and run state before calling this method. Here the response
    /// payload is validated against `limits`, the pending entry and its token
    /// are removed under the table lock, and the single
    /// [`InteractionResolution`] is recorded for the waiter. A second resolve
    /// of the same token, a token already revoked or closed, or a payload
    /// outside the runtime value limits is rejected with
    /// [`RuntimeErrorCode::InteractionRejected`]; a rejected payload leaves
    /// the pending request live so a corrected response can still answer it.
    pub(crate) fn resolve_token(
        &self,
        token: InteractionToken,
        decision: ApprovalDecision,
        payload: HostValue,
        limits: &ValueLimits,
    ) -> Result<InteractionResolution, RuntimeError> {
        validate_interaction_payload("interaction response payload", &payload, limits)?;
        let mut state = lock(&self.state);
        if state.closed {
            return Err(interaction_rejected(format!(
                "app instance {} has stopped",
                self.instance_id
            )));
        }
        let request_id = *state.by_token.get(&token).ok_or_else(|| {
            interaction_rejected(format!(
                "the interaction token is unknown, foreign, revoked or already resolved for app instance {}",
                self.instance_id
            ))
        })?;
        let entry = state.pending.remove(&request_id).ok_or_else(|| {
            interaction_rejected(format!(
                "the interaction request {request_id} is no longer pending"
            ))
        })?;
        let _removed = state.by_token.remove(&token);
        let resolution = InteractionResolution::new(entry.request.request_id(), decision, payload);
        self.advance_revision(&mut state);
        let _previous = entry
            .outcome
            .send_replace(InteractionWaitOutcome::Resolved(resolution.clone()));
        Ok(resolution)
    }

    /// Revokes one pending request by correlation identity.
    ///
    /// Returns whether a live pending request was removed; repeated revocation
    /// is idempotent and returns `false`.
    pub(crate) fn revoke_request(&self, request_id: &InteractionRequestId, reason: &str) -> bool {
        let removed = {
            let mut state = lock(&self.state);
            let removed = take_matching(&mut state, |entry| {
                entry.request.request_id() == *request_id
            });
            if !removed.is_empty() {
                self.advance_revision(&mut state);
            }
            removed
        };
        let count = cancel_entries(removed, reason);
        count > 0
    }

    /// Revokes one pending request by opaque token.
    ///
    /// Returns whether a live pending request was removed; repeated revocation
    /// is idempotent and returns `false`.
    pub(crate) fn revoke_token(&self, token: InteractionToken, reason: &str) -> bool {
        let removed = {
            let mut state = lock(&self.state);
            let removed = take_matching(&mut state, |entry| entry.token == token);
            if !removed.is_empty() {
                self.advance_revision(&mut state);
            }
            removed
        };
        let count = cancel_entries(removed, reason);
        count > 0
    }

    /// Revokes every pending request bound to one run.
    ///
    /// Returns how many live pending requests were removed; repeated
    /// revocation is idempotent and returns zero.
    pub(crate) fn revoke_run(&self, run: &RunId, reason: &str) -> usize {
        let removed = {
            let mut state = lock(&self.state);
            let removed = take_matching(&mut state, |entry| entry.request.run_id() == Some(run));
            if !removed.is_empty() {
                self.advance_revision(&mut state);
            }
            removed
        };
        cancel_entries(removed, reason)
    }

    /// Revokes one plugin activation generation and tombstones it exactly.
    ///
    /// Every pending request bound to `plugin_id` at exactly `generation` is
    /// removed and its waiter resolved as cancelled. That exact generation is
    /// recorded as revoked so a delayed open bound to it is rejected, while an
    /// older still-serving generation and a later reload with a fresh
    /// generation can still register requests. Returns how many live pending
    /// requests were removed; repeated revocation is idempotent and returns
    /// zero.
    pub(crate) fn revoke_plugin_generation(
        &self,
        plugin_id: &PluginId,
        generation: Generation,
        reason: &str,
    ) -> usize {
        let removed = {
            let mut state = lock(&self.state);
            let revoked = state
                .revoked_generations
                .entry(plugin_id.clone())
                .or_default();
            let _inserted = revoked.insert(generation);
            while revoked.len() > 16 {
                let _evicted = revoked.pop_first();
            }
            let removed = take_matching(&mut state, |entry| {
                entry.request.plugin_id() == plugin_id && entry.request.generation() == generation
            });
            if !removed.is_empty() {
                self.advance_revision(&mut state);
            }
            removed
        };
        cancel_entries(removed, reason)
    }

    /// Closes the table, revoking every pending request and rejecting late
    /// opens for this instance.
    ///
    /// Returns how many live pending requests were removed. Closing is
    /// idempotent; a closed table stays closed so a stopped or aborted app
    /// instance cannot regain pending interaction authority.
    pub(crate) fn close(&self, reason: &str) -> usize {
        let removed = {
            let mut state = lock(&self.state);
            if state.closed {
                Vec::new()
            } else {
                state.closed = true;
                state.by_token.clear();
                let removed = std::mem::take(&mut state.pending)
                    .into_values()
                    .collect::<Vec<_>>();
                self.advance_revision(&mut state);
                removed
            }
        };
        cancel_entries(removed, reason)
    }
}

/// Removes every pending entry matching `predicate` from the table.
fn take_matching(
    state: &mut InteractionState,
    mut predicate: impl FnMut(&PendingEntry) -> bool,
) -> Vec<PendingEntry> {
    let ids: Vec<InteractionRequestId> = state
        .pending
        .iter()
        .filter_map(|(request_id, entry)| predicate(entry).then_some(*request_id))
        .collect();
    let mut removed = Vec::with_capacity(ids.len());
    for request_id in ids {
        if let Some(entry) = state.pending.remove(&request_id) {
            let _removed = state.by_token.remove(&entry.token);
            removed.push(entry);
        }
    }
    removed
}

/// Resolves removed entries as cancelled and returns how many were removed.
fn cancel_entries(entries: Vec<PendingEntry>, reason: &str) -> usize {
    let count = entries.len();
    let error = interaction_cancelled(reason);
    for entry in entries {
        let _previous = entry
            .outcome
            .send_replace(InteractionWaitOutcome::Cancelled(error.clone()));
    }
    count
}

fn allocate_request_id() -> InteractionRequestId {
    InteractionRequestId::from_raw(NEXT_INTERACTION_REQUEST.fetch_add(1, Ordering::Relaxed))
}

fn allocate_token() -> InteractionToken {
    InteractionToken::from_raw(NEXT_INTERACTION_TOKEN.fetch_add(1, Ordering::Relaxed))
}

/// Builds the structured rejection error for an invalid interaction operation.
pub(crate) fn interaction_rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::InteractionRejected, message)
}

/// Builds the structured cancellation error for a revoked pending request.
pub(crate) fn interaction_cancelled(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::InteractionCancelled, message)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
