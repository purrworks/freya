//! Runtime-owned action token bindings, authorization and revocation.
//!
//! [`UiActionBindings`] is the action binding table the runtime owns for one
//! app instance. Validating a view tree issues one opaque [`UiActionToken`]
//! per declared action and records the instance, kernel scope, plugin
//! identity, activation generation, view contribution, action name and
//! snapshot revision that authorized it. Frontends receive only the opaque
//! token inside a published node and never a binding or this table.
//!
//! Only the runtime may issue tokens: the table is not exposed through
//! [`RuntimeHandle`](crate::RuntimeHandle), and a request is authorized only
//! while its binding is live, the expected app instance matches and the
//! snapshot revision is current. The runtime revokes bindings for an unloaded
//! or reloaded contribution, activation, scope or instance through the
//! table's revocation methods, and clears the table when the instance stops or
//! its start is aborted. Revocation is idempotent and tokens are never
//! reissued, so a revoked token stays rejected even after later tokens are
//! issued.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use freya_kernel::{Generation, PluginId, ScopeId};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;
use crate::ui::{UiActionToken, UiContributionId};

/// Process-wide source of action token identities.
///
/// The counter starts at one so an issued token is never zero, and it only
/// moves forward, so a revoked token is never handed out again.
static NEXT_ACTION_TOKEN: AtomicU64 = AtomicU64::new(1);

/// One runtime-issued authorization behind a [`UiActionToken`].
///
/// A binding records every fact the runtime checks or uses to revoke authority
/// for one view action: the app instance, kernel scope, plugin identity,
/// activation generation, view contribution, action name and snapshot
/// revision. Bindings are created with [`UiActionBinding::new`], stored by
/// [`UiActionBindings::issue`] under a freshly issued token and returned by
/// [`UiActionBindings::authorize`]; a frontend never constructs or reads one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiActionBinding {
    instance_id: AppInstanceId,
    scope_id: ScopeId,
    plugin_id: PluginId,
    generation: Generation,
    contribution_id: UiContributionId,
    action: String,
    revision: u64,
}

impl UiActionBinding {
    /// Creates the binding description for one view action.
    ///
    /// Only the runtime's [`UiActionBindings`] table turns a binding into an
    /// authorization by issuing a [`UiActionToken`] for it; frontends and Lua
    /// packages never construct a binding.
    pub fn new(
        instance_id: AppInstanceId,
        scope_id: ScopeId,
        plugin_id: PluginId,
        generation: Generation,
        contribution_id: UiContributionId,
        action: impl Into<String>,
        revision: u64,
    ) -> Self {
        Self {
            instance_id,
            scope_id,
            plugin_id,
            generation,
            contribution_id,
            action: action.into(),
            revision,
        }
    }

    /// Returns the app instance that owns the action.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the kernel scope of the plugin activation that declared the action.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the plugin that declared the view and action.
    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    /// Returns the activation generation that declared the view and action.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the view contribution the action belongs to.
    pub fn contribution_id(&self) -> &UiContributionId {
        &self.contribution_id
    }

    /// Returns the action name the view declared.
    pub fn action(&self) -> &str {
        &self.action
    }

    /// Returns the snapshot revision the token was issued for.
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

/// The runtime-owned action binding table for one app instance.
///
/// The table issues opaque [`UiActionToken`] values and maps each live token
/// to its [`UiActionBinding`]. Tokens are process-wide unique, non-zero and
/// monotonic, so a token that was revoked or cleared is never issued again.
/// The runtime owns one table per app instance, initializes it when the
/// instance starts and clears it when the instance stops or its start is
/// aborted. `RuntimeHandle` never exposes the table, and a frontend only
/// holds opaque tokens taken from published [`UiSnapshot`](crate::UiSnapshot)
/// trees; only the runtime may issue tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiActionBindings {
    bindings: HashMap<UiActionToken, UiActionBinding>,
}

impl UiActionBindings {
    /// Creates an empty action binding table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues one opaque token bound to a view action at a snapshot revision.
    ///
    /// The token is unique, non-zero and never reused. The binding retains
    /// every identity field the runtime supplied until it is revoked or
    /// cleared.
    pub fn issue(&mut self, binding: UiActionBinding) -> UiActionToken {
        let token = issue_token();
        let _previous = self.bindings.insert(token, binding);
        token
    }

    /// Returns whether `token` is a live token in this table.
    ///
    /// The runtime uses this lookup to locate the app instance whose table
    /// issued an opaque token before validating the binding.
    pub(crate) fn contains(&self, token: UiActionToken) -> bool {
        self.bindings.contains_key(&token)
    }

    /// Returns the binding behind `token`, when it is still live.
    ///
    /// Snapshot publication uses this lookup to re-authorize an unchanged
    /// view's tokens for a newer revision without re-rendering that view.
    pub(crate) fn binding(&self, token: UiActionToken) -> Option<&UiActionBinding> {
        self.bindings.get(&token)
    }

    /// Removes one live binding by token.
    ///
    /// Returns the removed binding, or `None` when the token was already
    /// revoked or unknown.
    pub(crate) fn revoke_token(&mut self, token: UiActionToken) -> Option<UiActionBinding> {
        self.bindings.remove(&token)
    }

    /// Authorizes one action token against the expected instance and revision.
    ///
    /// The token must belong to a live binding, its binding must be for
    /// `instance_id`, and its binding must have been issued for `revision`.
    /// Any unknown, revoked, cross-instance or stale token is rejected with
    /// [`RuntimeErrorCode::UiActionRejected`] before a Lua callback could run.
    /// A live token returns a copy of its binding.
    pub fn authorize(
        &self,
        token: UiActionToken,
        instance_id: &AppInstanceId,
        revision: u64,
    ) -> Result<UiActionBinding, RuntimeError> {
        let binding = self
            .bindings
            .get(&token)
            .ok_or_else(|| rejected("the UI action token is unknown or revoked"))?;
        if &binding.instance_id != instance_id {
            return Err(rejected(format!(
                "the UI action token belongs to app instance {} rather than {instance_id}",
                binding.instance_id
            )));
        }
        if binding.revision != revision {
            return Err(rejected(format!(
                "the UI action token was issued for snapshot revision {} rather than revision {revision}",
                binding.revision
            )));
        }
        Ok(binding.clone())
    }

    /// Revokes every live token issued for one view contribution.
    ///
    /// Returns how many live bindings were removed. Revoking a contribution
    /// with no live bindings removes nothing and returns zero, so repeated
    /// revocation is idempotent.
    pub fn revoke_contribution(&mut self, contribution_id: &UiContributionId) -> usize {
        self.retain(|binding| binding.contribution_id != *contribution_id)
    }

    /// Revokes every live token issued for one plugin activation.
    ///
    /// An activation is identified by its plugin identity and generation. A
    /// reload allocates a fresh generation, so revoking the previous
    /// generation leaves bindings issued by the new activation untouched.
    /// Returns how many live bindings were removed; repeated revocation is
    /// idempotent.
    pub fn revoke_activation(&mut self, plugin_id: &PluginId, generation: Generation) -> usize {
        self.retain(|binding| {
            !(binding.plugin_id == *plugin_id && binding.generation == generation)
        })
    }

    /// Revokes every live token issued in one kernel scope.
    ///
    /// Returns how many live bindings were removed; repeated revocation is
    /// idempotent.
    pub fn revoke_scope(&mut self, scope_id: ScopeId) -> usize {
        self.retain(|binding| binding.scope_id != scope_id)
    }

    /// Revokes every live token issued for one app instance.
    ///
    /// Returns how many live bindings were removed; repeated revocation is
    /// idempotent.
    pub fn revoke_instance(&mut self, instance_id: &AppInstanceId) -> usize {
        self.retain(|binding| binding.instance_id != *instance_id)
    }

    /// Revokes every live token in the table.
    ///
    /// Returns how many live bindings were removed. Clearing an empty table
    /// returns zero, so repeated clearing is idempotent; previously issued
    /// tokens remain permanently invalid because token identities are never
    /// reused.
    pub fn clear(&mut self) -> usize {
        let removed = self.bindings.len();
        self.bindings.clear();
        removed
    }

    fn retain<F>(&mut self, mut keep: F) -> usize
    where
        F: FnMut(&UiActionBinding) -> bool,
    {
        let before = self.bindings.len();
        self.bindings.retain(|_, binding| keep(binding));
        before - self.bindings.len()
    }
}

fn issue_token() -> UiActionToken {
    UiActionToken::from_raw(NEXT_ACTION_TOKEN.fetch_add(1, Ordering::Relaxed))
}

fn rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::UiActionRejected, message)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use freya_kernel::{KernelName, Scope};

    use super::*;
    use crate::ui::UiActionToken;

    fn test_instance(sequence: u64) -> AppInstanceId {
        AppInstanceId::from_name(KernelName::from_string(format!(
            "freya.instance.{sequence}"
        )))
    }

    fn test_scope() -> ScopeId {
        Scope::new_root().id()
    }

    fn test_plugin(name: &str) -> PluginId {
        PluginId::from_string(name.to_owned())
    }

    fn binding(
        instance: &AppInstanceId,
        scope: ScopeId,
        plugin: &PluginId,
        generation: Generation,
        contribution: impl Into<UiContributionId>,
        action: &str,
        revision: u64,
    ) -> UiActionBinding {
        UiActionBinding::new(
            instance.clone(),
            scope,
            plugin.clone(),
            generation,
            contribution.into(),
            action,
            revision,
        )
    }

    fn assert_rejected(
        result: Result<UiActionBinding, RuntimeError>,
        context: &str,
    ) -> RuntimeError {
        match result {
            Ok(binding) => panic!(
                "{context}: expected a rejection but authorized action {}",
                binding.action()
            ),
            Err(error) => {
                assert_eq!(
                    error.code(),
                    RuntimeErrorCode::UiActionRejected,
                    "{context}: unexpected error code"
                );
                assert!(
                    !error.message().is_empty(),
                    "{context}: a rejection carries a message"
                );
                error
            }
        }
    }

    #[test]
    fn issued_action_tokens_are_unique_non_zero_and_keep_every_binding_field() {
        let mut bindings = UiActionBindings::new();
        let instance = test_instance(1);
        let scope = test_scope();
        let plugin = test_plugin("chat.panel");
        let generation = Generation::allocate();
        let contribution = UiContributionId::from("chat.main");

        let send = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            generation,
            contribution.clone(),
            "send",
            7,
        ));
        let cancel = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            generation,
            contribution.clone(),
            "cancel",
            7,
        ));

        let mut other = UiActionBindings::new();
        let elsewhere = other.issue(binding(
            &test_instance(2),
            test_scope(),
            &test_plugin("chat.panel"),
            Generation::allocate(),
            "chat.main",
            "send",
            7,
        ));

        let issued = [send, cancel, elsewhere];
        let unique: HashSet<UiActionToken> = issued.iter().copied().collect();
        assert_eq!(
            unique.len(),
            issued.len(),
            "every issued action token must be unique"
        );
        for token in issued {
            assert_ne!(
                token,
                UiActionToken::for_test(0),
                "an issued action token must never be zero"
            );
        }

        let binding = match bindings.authorize(send, &instance, 7) {
            Ok(binding) => binding,
            Err(error) => panic!("the issued token did not authorize: {error}"),
        };
        assert_eq!(binding.instance_id(), &instance);
        assert_eq!(binding.scope_id(), scope);
        assert_eq!(binding.plugin_id(), &plugin);
        assert_eq!(binding.generation(), generation);
        assert_eq!(binding.contribution_id(), &contribution);
        assert_eq!(binding.action(), "send");
        assert_eq!(binding.revision(), 7);

        let other_binding = match bindings.authorize(cancel, &instance, 7) {
            Ok(binding) => binding,
            Err(error) => panic!("the second issued token did not authorize: {error}"),
        };
        assert_eq!(other_binding.action(), "cancel");
        assert_eq!(other_binding.contribution_id(), &contribution);
    }

    #[test]
    fn authorizing_an_issued_token_succeeds_for_matching_instance_and_revision() {
        let mut bindings = UiActionBindings::new();
        let instance = test_instance(1);
        let token = bindings.issue(binding(
            &instance,
            test_scope(),
            &test_plugin("chat.panel"),
            Generation::allocate(),
            "chat.main",
            "send",
            3,
        ));

        let binding = match bindings.authorize(token, &instance, 3) {
            Ok(binding) => binding,
            Err(error) => panic!("the live token must authorize: {error}"),
        };
        assert_eq!(binding.action(), "send");
        assert_eq!(binding.instance_id(), &instance);
        assert_eq!(binding.revision(), 3);
    }

    #[test]
    fn unknown_or_forged_action_tokens_are_rejected() {
        let mut bindings = UiActionBindings::new();
        let instance = test_instance(1);
        let forged = UiActionToken::for_test(u64::MAX);

        let _first = assert_rejected(
            bindings.authorize(forged, &instance, 0),
            "an empty table must reject a forged token",
        );

        let issued = bindings.issue(binding(
            &instance,
            test_scope(),
            &test_plugin("chat.panel"),
            Generation::allocate(),
            "chat.main",
            "send",
            1,
        ));
        assert_ne!(issued, forged);
        let _second = assert_rejected(
            bindings.authorize(forged, &instance, 1),
            "a forged token must stay rejected after real tokens are issued",
        );
    }

    #[test]
    fn cross_instance_action_tokens_are_rejected() {
        let mut bindings = UiActionBindings::new();
        let first = test_instance(1);
        let second = test_instance(2);
        let token = bindings.issue(binding(
            &first,
            test_scope(),
            &test_plugin("chat.panel"),
            Generation::allocate(),
            "chat.main",
            "send",
            1,
        ));

        let error = assert_rejected(
            bindings.authorize(token, &second, 1),
            "a token must not authorize on another instance",
        );
        assert!(error.message().contains(&first.to_string()));
        assert!(error.message().contains(&second.to_string()));
        assert!(
            bindings.authorize(token, &first, 1).is_ok(),
            "the owning instance still authorizes the token"
        );
    }

    #[test]
    fn stale_revision_action_tokens_are_rejected() {
        let mut bindings = UiActionBindings::new();
        let instance = test_instance(1);
        let scope = test_scope();
        let plugin = test_plugin("chat.panel");
        let generation = Generation::allocate();
        let stale = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));
        let current = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            2,
        ));

        let _error = assert_rejected(
            bindings.authorize(stale, &instance, 2),
            "a token from an older snapshot revision must be rejected",
        );
        assert_rejected(
            bindings.authorize(current, &instance, 1),
            "a token must not authorize for an older expected revision",
        );
        assert!(
            bindings.authorize(current, &instance, 2).is_ok(),
            "the current revision authorizes its own token"
        );
        assert!(
            bindings.authorize(stale, &instance, 1).is_ok(),
            "a binding matches only the revision it was issued for"
        );
    }

    #[test]
    fn revoking_by_contribution_rejects_only_that_views_tokens() {
        let mut bindings = UiActionBindings::new();
        let instance = test_instance(1);
        let scope = test_scope();
        let plugin = test_plugin("chat.panel");
        let generation = Generation::allocate();
        let first_view = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));
        let second_view_action = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            generation,
            "chat.main",
            "cancel",
            1,
        ));
        let unrelated = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            generation,
            "chat.sidebar",
            "toggle",
            1,
        ));

        assert_eq!(
            bindings.revoke_contribution(&UiContributionId::new("chat.main")),
            2
        );
        let _first = assert_rejected(
            bindings.authorize(first_view, &instance, 1),
            "a revoked view token must be rejected",
        );
        assert_rejected(
            bindings.authorize(second_view_action, &instance, 1),
            "every action token of the revoked view must be rejected",
        );
        assert!(
            bindings.authorize(unrelated, &instance, 1).is_ok(),
            "another view's token must remain valid"
        );
        assert_eq!(
            bindings.revoke_contribution(&UiContributionId::new("chat.main")),
            0,
            "repeated contribution revocation is idempotent"
        );
        assert!(bindings.authorize(unrelated, &instance, 1).is_ok());
    }

    #[test]
    fn revoking_an_activation_rejects_only_that_plugin_generations_tokens() {
        let mut bindings = UiActionBindings::new();
        let instance = test_instance(1);
        let scope = test_scope();
        let plugin = test_plugin("chat.panel");
        let old_generation = Generation::allocate();
        let new_generation = Generation::allocate();
        let old_first = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            old_generation,
            "chat.main",
            "send",
            1,
        ));
        let old_second = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            old_generation,
            "chat.sidebar",
            "toggle",
            1,
        ));
        let reloaded = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            new_generation,
            "chat.main",
            "send",
            2,
        ));
        let other_plugin = bindings.issue(binding(
            &instance,
            scope,
            &test_plugin("chat.other"),
            old_generation,
            "chat.main",
            "send",
            1,
        ));

        assert_eq!(bindings.revoke_activation(&plugin, old_generation), 2);
        let _old_first = assert_rejected(
            bindings.authorize(old_first, &instance, 1),
            "the previous activation's first token must be rejected",
        );
        assert_rejected(
            bindings.authorize(old_second, &instance, 1),
            "every token of the revoked activation must be rejected",
        );
        assert!(
            bindings.authorize(reloaded, &instance, 2).is_ok(),
            "the reloaded activation's token must remain valid"
        );
        assert!(
            bindings.authorize(other_plugin, &instance, 1).is_ok(),
            "another plugin's token must remain valid"
        );
        assert_eq!(
            bindings.revoke_activation(&plugin, old_generation),
            0,
            "repeated activation revocation is idempotent"
        );
    }

    #[test]
    fn revoking_a_scope_rejects_only_tokens_bound_to_that_scope() {
        let mut bindings = UiActionBindings::new();
        let instance = test_instance(1);
        let plugin = test_plugin("chat.panel");
        let generation = Generation::allocate();
        let closed_scope = test_scope();
        let live_scope = test_scope();
        let closed_first = bindings.issue(binding(
            &instance,
            closed_scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));
        let closed_second = bindings.issue(binding(
            &instance,
            closed_scope,
            &plugin,
            generation,
            "chat.sidebar",
            "toggle",
            1,
        ));
        let live = bindings.issue(binding(
            &instance,
            live_scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));

        assert_eq!(bindings.revoke_scope(closed_scope), 2);
        let _first = assert_rejected(
            bindings.authorize(closed_first, &instance, 1),
            "a token in the revoked scope must be rejected",
        );
        assert_rejected(
            bindings.authorize(closed_second, &instance, 1),
            "every token in the revoked scope must be rejected",
        );
        assert!(
            bindings.authorize(live, &instance, 1).is_ok(),
            "a token in another scope must remain valid"
        );
        assert_eq!(
            bindings.revoke_scope(closed_scope),
            0,
            "repeated scope revocation is idempotent"
        );
    }

    #[test]
    fn revoking_an_instance_rejects_only_tokens_bound_to_that_instance() {
        let mut bindings = UiActionBindings::new();
        let stopped = test_instance(1);
        let live = test_instance(2);
        let scope = test_scope();
        let plugin = test_plugin("chat.panel");
        let generation = Generation::allocate();
        let stopped_first = bindings.issue(binding(
            &stopped,
            scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));
        let stopped_second = bindings.issue(binding(
            &stopped,
            scope,
            &plugin,
            generation,
            "chat.sidebar",
            "toggle",
            1,
        ));
        let live_token = bindings.issue(binding(
            &live,
            scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));

        assert_eq!(bindings.revoke_instance(&stopped), 2);
        let _first = assert_rejected(
            bindings.authorize(stopped_first, &stopped, 1),
            "a token of the revoked instance must be rejected",
        );
        assert_rejected(
            bindings.authorize(stopped_second, &stopped, 1),
            "every token of the revoked instance must be rejected",
        );
        assert!(
            bindings.authorize(live_token, &live, 1).is_ok(),
            "another instance's token must remain valid"
        );
        assert_eq!(
            bindings.revoke_instance(&stopped),
            0,
            "repeated instance revocation is idempotent"
        );
    }

    #[test]
    fn clearing_revokes_every_token_idempotently_and_keeps_tokens_invalid() {
        let mut bindings = UiActionBindings::new();
        let first = test_instance(1);
        let second = test_instance(2);
        let scope = test_scope();
        let plugin = test_plugin("chat.panel");
        let generation = Generation::allocate();
        let first_token = bindings.issue(binding(
            &first,
            scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));
        let second_token = bindings.issue(binding(
            &second,
            scope,
            &plugin,
            generation,
            "chat.sidebar",
            "toggle",
            1,
        ));

        assert_eq!(bindings.clear(), 2);
        let _first = assert_rejected(
            bindings.authorize(first_token, &first, 1),
            "clearing must reject the first instance's token",
        );
        assert_rejected(
            bindings.authorize(second_token, &second, 1),
            "clearing must reject the second instance's token",
        );
        assert_eq!(bindings.clear(), 0, "repeated clearing is idempotent");

        let replacement = bindings.issue(binding(
            &first,
            scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));
        assert_ne!(
            replacement, first_token,
            "a cleared token is never reissued"
        );
        assert!(
            bindings.authorize(replacement, &first, 1).is_ok(),
            "a token issued after clearing authorizes normally"
        );
        assert_rejected(
            bindings.authorize(first_token, &first, 1),
            "an old revoked token stays invalid after new tokens are issued",
        );
    }

    #[test]
    fn revoking_one_contribution_does_not_reactivate_its_old_tokens() {
        let mut bindings = UiActionBindings::new();
        let instance = test_instance(1);
        let scope = test_scope();
        let plugin = test_plugin("chat.panel");
        let generation = Generation::allocate();
        let old = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));
        assert_eq!(
            bindings.revoke_contribution(&UiContributionId::new("chat.main")),
            1
        );

        let new = bindings.issue(binding(
            &instance,
            scope,
            &plugin,
            generation,
            "chat.main",
            "send",
            1,
        ));
        assert_ne!(new, old, "reissued bindings receive fresh tokens");
        assert!(
            bindings.authorize(new, &instance, 1).is_ok(),
            "the new token authorizes"
        );
        assert_rejected(
            bindings.authorize(old, &instance, 1),
            "the revoked token must not become valid again",
        );
    }
}
