//! The runtime-owned Host Capability Broker contract.

use std::collections::{BTreeMap, BTreeSet};

use freya_kernel::{Generation, KernelName, PluginId, ScopeId};
use freya_lua_host::CallContext;

use crate::capability::{
    CapabilityDeclaration, CapabilityGrant, CapabilityRequest, EffectiveGrants,
};
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;

/// The runtime-resolved caller identity a capability declaration or grant is
/// bound to.
///
/// Every field is assigned by Rust from live runtime state: the app package
/// identity, app instance, plugin package, activation generation and kernel
/// scope of the invocation identified by a [`CallContext`]. Call contexts
/// identify the caller; they never carry grants or capability objects. Lua
/// scripts cannot construct or rewrite a subject, and a subject includes the
/// activation generation and scope so a grant for one activation, plugin,
/// instance or scope never authorizes another.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CapabilitySubject {
    app_id: KernelName,
    instance_id: AppInstanceId,
    plugin_id: PluginId,
    generation: Generation,
    scope_id: ScopeId,
}

impl CapabilitySubject {
    /// Creates the subject identity for one live activation.
    ///
    /// Callers outside the runtime must not derive these values from scripts
    /// or user input. The runtime constructs the subject from the live app
    /// instance, the plugin activation executing the callback, its allocated
    /// generation and its kernel scope; a subject describes identity only and
    /// grants no authority by itself.
    pub fn new(
        app_id: impl Into<KernelName>,
        instance_id: AppInstanceId,
        plugin_id: PluginId,
        generation: Generation,
        scope_id: ScopeId,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            instance_id,
            plugin_id,
            generation,
            scope_id,
        }
    }

    /// Resolves the subject for one runtime invocation.
    ///
    /// The app, instance and plugin identities come from the Rust-created
    /// [`CallContext`]; `generation` and `scope_id` identify the live
    /// activation the runtime resolved for that callback, never the newest
    /// activation for the same plugin name and never a value supplied by Lua.
    /// Missing or empty caller identity fails closed with
    /// [`RuntimeErrorCode::CapabilityDenied`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::CapabilityDenied`] when the call context
    /// lacks an application, app-instance or plugin identity.
    pub fn from_call_context(
        context: &CallContext,
        generation: Generation,
        scope_id: ScopeId,
    ) -> Result<Self, RuntimeError> {
        let app_id = required_identity(context.app_id(), "application")?;
        let instance_id = required_identity(context.instance_id(), "app instance")?;
        let plugin_id = required_identity(context.plugin_id(), "plugin")?;
        Ok(Self {
            app_id: KernelName::from_string(app_id.to_owned()),
            instance_id: AppInstanceId::from_name(KernelName::from_string(instance_id.to_owned())),
            plugin_id: PluginId::from_string(plugin_id.to_owned()),
            generation,
            scope_id,
        })
    }

    /// Returns the app package identity that owns the instance.
    pub fn app_id(&self) -> &KernelName {
        &self.app_id
    }

    /// Returns the app instance identity.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the plugin or app package identity executing the callback.
    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    /// Returns the activation generation the grant is bound to.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the kernel scope that hosts the activation.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }
}

fn required_identity<'a>(value: Option<&'a str>, kind: &str) -> Result<&'a str, RuntimeError> {
    match value {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(denied(format!(
            "a capability check requires a caller {kind} identity"
        ))),
    }
}

/// Where one subject's declarations and approvals stand.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SubjectState {
    Declared {
        declaration: CapabilityDeclaration,
        approved: BTreeSet<CapabilityGrant>,
    },
    Revoked,
}

/// The runtime-owned Host Capability Broker.
///
/// The broker owns declared requests and host-approved effective grants for
/// capability subjects. Grants live in this runtime state and never in Lua,
/// the Lua host, a [`CallContext`] or a frontend snapshot: a context only
/// identifies the caller, and the runtime resolves the subject from the live
/// app instance and activation. No capability object or OS handle is stored
/// here; the broker decides authority as plain data with stable codes, and the
/// runtime's guarded dispatcher and capability adapters consume that decision.
///
/// The authority rules are:
///
/// - A manifest or configuration declaration is a request only. Recording it
///   with [`declare`](Self::declare) grants nothing.
/// - [`approve`](Self::approve) is the only method that records a host-approved
///   effective grant, and it accepts a grant only when it matches a request
///   the same subject declared. Undeclared capabilities stay absent.
/// - [`check`](Self::check) reads only the caller subject's own effective
///   grants. A high-privilege callee's grants are never added; a callee that
///   performs a privileged operation on behalf of a caller must check the
///   original caller's subject.
/// - Revoking a subject, plugin, instance or scope replaces its state with a
///   tombstone. Later checks report [`RuntimeErrorCode::CapabilityRevoked`]
///   and later declarations or approvals are refused, so unload, reload and
///   stop authority cannot be resurrected on the old subject. A reload
///   allocates a fresh generation and therefore a new subject that must
///   declare and be approved again.
/// - Every check is fail-closed: an undeclared subject or request reports
///   [`RuntimeErrorCode::CapabilityUndeclared`], a declared request without an
///   approved grant reports [`RuntimeErrorCode::CapabilityDenied`], and an
///   absent broker or missing caller identity denies rather than falling back
///   to ambient authority.
///
/// The broker performs no OS I/O. The runtime owns one broker in runtime state,
/// consults it from the guarded tool dispatcher for
/// [`CapabilityRequest::ToolCall`], on each `freya.storage`, `freya.network`
/// and `freya.process` operation for the exact `Storage`, `Network(host)` and
/// `Process` request, and revokes activation subjects on plugin unload or
/// reload, instance stop and scope close. Capability families whose guarded
/// adapters are absent fail closed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostCapabilityBroker {
    subjects: BTreeMap<CapabilitySubject, SubjectState>,
    revoked_instances: BTreeSet<AppInstanceId>,
    revoked_scopes: BTreeSet<ScopeId>,
}

impl HostCapabilityBroker {
    /// Creates an empty broker that grants nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the capability requests a manifest or configuration declares
    /// for `subject`.
    ///
    /// Declaration records requests only and never grants authority:
    /// [`effective_grants`](Self::effective_grants) stays empty and
    /// [`check`](Self::check) denies every declared request until the host
    /// approves a matching grant. Declaring the same live subject again
    /// replaces its request set and drops approvals that no longer match a
    /// declared request. A revoked subject cannot be declared again; a reload
    /// allocates a fresh generation and therefore a distinct subject.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::CapabilityRevoked`] when `subject`, its
    /// app instance or its kernel scope was revoked.
    pub fn declare(
        &mut self,
        subject: &CapabilitySubject,
        declaration: CapabilityDeclaration,
    ) -> Result<(), RuntimeError> {
        if self.is_revoked(subject) {
            return Err(revoked(
                "a revoked capability subject cannot be declared again",
            ));
        }
        if let Some(SubjectState::Declared {
            declaration: existing,
            approved,
        }) = self.subjects.get_mut(subject)
        {
            approved.retain(|grant| {
                declaration
                    .requests()
                    .iter()
                    .any(|request| grant.allows(request))
            });
            *existing = declaration;
            return Ok(());
        }
        let _previous = self.subjects.insert(
            subject.clone(),
            SubjectState::Declared {
                declaration,
                approved: BTreeSet::new(),
            },
        );
        Ok(())
    }

    /// Records host approval of granted capabilities for `subject`.
    ///
    /// Every grant must match a request `subject` declared. The operation is
    /// atomic: if any grant is undeclared, the broker records none of them.
    /// Approval is the host-authority step, and returns the subject's effective
    /// grants after the approval is applied.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::CapabilityUndeclared`] when the subject has
    /// no declaration or a grant does not match any declared request, and
    /// [`RuntimeErrorCode::CapabilityRevoked`] when the subject, its app
    /// instance or its kernel scope was revoked.
    pub fn approve(
        &mut self,
        subject: &CapabilitySubject,
        grants: impl IntoIterator<Item = CapabilityGrant>,
    ) -> Result<EffectiveGrants, RuntimeError> {
        if self.is_revoked(subject) {
            return Err(revoked(
                "a revoked capability subject cannot be approved again",
            ));
        }
        let state = self.subjects.get_mut(subject).ok_or_else(|| {
            undeclared("capability approval requires a subject with declared requests")
        })?;
        let SubjectState::Declared {
            declaration,
            approved,
        } = state
        else {
            return Err(revoked(
                "a revoked capability subject cannot be approved again",
            ));
        };
        let grants: Vec<CapabilityGrant> = grants.into_iter().collect();
        for grant in &grants {
            if !declaration
                .requests()
                .iter()
                .any(|request| grant.allows(request))
            {
                return Err(undeclared(format!(
                    "the capability grant `{grant}` does not match any declared request"
                )));
            }
        }
        for grant in grants {
            let _inserted = approved.insert(grant);
        }
        Ok(EffectiveGrants::new(approved.iter().cloned()))
    }

    /// Returns the host-approved effective grants currently effective for
    /// `subject`.
    ///
    /// An unknown or revoked subject has no grants. A declaration alone never
    /// appears here.
    pub fn effective_grants(&self, subject: &CapabilitySubject) -> EffectiveGrants {
        match self.subjects.get(subject) {
            Some(SubjectState::Declared { approved, .. }) => {
                EffectiveGrants::new(approved.iter().cloned())
            }
            Some(SubjectState::Revoked) | None => EffectiveGrants::empty(),
        }
    }

    /// Checks one capability request for `subject` against its own effective
    /// grants.
    ///
    /// The subject and its host-approved grants are the only input. A
    /// high-privilege callee's grants are never added, and an operation
    /// delegated on behalf of a caller is checked against the original
    /// caller's subject. On success the matching [`CapabilityGrant`] is
    /// returned as plain data; it is a decision, not an OS capability handle.
    ///
    /// # Errors
    ///
    /// - [`RuntimeErrorCode::CapabilityRevoked`] when the subject, its app
    ///   instance or its kernel scope was revoked by unload, reload, stop or
    ///   an explicit revocation;
    /// - [`RuntimeErrorCode::CapabilityUndeclared`] when the subject has no
    ///   declaration or did not request this capability;
    /// - [`RuntimeErrorCode::CapabilityDenied`] when the capability was
    ///   declared but the host has not approved a matching grant.
    pub fn check(
        &self,
        subject: &CapabilitySubject,
        request: &CapabilityRequest,
    ) -> Result<CapabilityGrant, RuntimeError> {
        if self.is_revoked(subject) {
            return Err(revoked(format!(
                "the capability subject for `{request}` has been revoked"
            )));
        }
        let state = self.subjects.get(subject).ok_or_else(|| {
            undeclared(format!(
                "the capability `{request}` was not declared by this caller"
            ))
        })?;
        let (declaration, approved) = match state {
            SubjectState::Declared {
                declaration,
                approved,
            } => (declaration, approved),
            SubjectState::Revoked => {
                return Err(revoked(format!(
                    "the capability subject for `{request}` has been revoked"
                )));
            }
        };
        if !declaration.contains(request) {
            return Err(undeclared(format!(
                "the capability `{request}` was not declared by this caller"
            )));
        }
        approved
            .iter()
            .find(|grant| grant.allows(request))
            .cloned()
            .ok_or_else(|| {
                denied(format!(
                    "the capability `{request}` was declared but not approved by the host"
                ))
            })
    }

    /// Revokes one exact subject.
    ///
    /// The subject is replaced by a revoked tombstone that drops its
    /// declarations and grants. Returns `true` when the subject was live and
    /// is now revoked, and `false` when it was unknown or already revoked. A
    /// previously unknown subject still receives a tombstone, so a late
    /// declaration or approval for that identity cannot gain authority.
    /// Revocation is terminal for that subject: later declarations, approvals
    /// and checks are refused with
    /// [`RuntimeErrorCode::CapabilityRevoked`].
    pub fn revoke_subject(&mut self, subject: &CapabilitySubject) -> bool {
        match self.subjects.get_mut(subject) {
            Some(state) => match state {
                SubjectState::Declared { .. } => {
                    *state = SubjectState::Revoked;
                    true
                }
                SubjectState::Revoked => false,
            },
            None => {
                let _previous = self.subjects.insert(subject.clone(), SubjectState::Revoked);
                false
            }
        }
    }

    /// Revokes every subject belonging to one plugin in one app instance.
    ///
    /// This covers unload and reload: a reload allocates a new generation, so
    /// the old subject stays revoked while the new activation starts with an
    /// empty declaration and must be approved again. Returns how many live
    /// subjects were newly revoked; repeated revocation is idempotent.
    pub fn revoke_plugin(&mut self, instance_id: &AppInstanceId, plugin_id: &PluginId) -> usize {
        self.revoke_where(|subject| {
            &subject.instance_id == instance_id && &subject.plugin_id == plugin_id
        })
    }

    /// Revokes every subject in one app instance.
    ///
    /// This is the stop revocation path: every plugin and generation in the
    /// instance loses its effective grants and remains revoked. The instance
    /// identity is also permanently marked revoked, so a later declaration or
    /// approval naming it is refused with
    /// [`RuntimeErrorCode::CapabilityRevoked`] and a stopped instance cannot
    /// regain authority. Returns how many live subjects were newly revoked;
    /// repeated revocation is idempotent.
    pub fn revoke_instance(&mut self, instance_id: &AppInstanceId) -> usize {
        let _inserted = self.revoked_instances.insert(instance_id.clone());
        self.revoke_where(|subject| &subject.instance_id == instance_id)
    }

    /// Revokes every subject bound to one kernel scope.
    ///
    /// This is the scope-close revocation path and removes authority even for
    /// subjects whose instance or plugin identity was not separately revoked.
    /// The scope identity is also permanently marked revoked, so a later
    /// declaration or approval naming a subject bound to it is refused. A
    /// closed kernel scope is never reopened, so this revocation is final.
    /// Returns how many live subjects were newly revoked; repeated revocation
    /// is idempotent.
    pub fn revoke_scope(&mut self, scope_id: ScopeId) -> usize {
        let _inserted = self.revoked_scopes.insert(scope_id);
        self.revoke_where(|subject| subject.scope_id == scope_id)
    }

    fn is_revoked(&self, subject: &CapabilitySubject) -> bool {
        self.revoked_instances.contains(&subject.instance_id)
            || self.revoked_scopes.contains(&subject.scope_id)
            || matches!(self.subjects.get(subject), Some(SubjectState::Revoked))
    }

    fn revoke_where(&mut self, mut predicate: impl FnMut(&CapabilitySubject) -> bool) -> usize {
        let mut count = 0;
        for (subject, state) in &mut self.subjects {
            if predicate(subject) && !matches!(state, SubjectState::Revoked) {
                *state = SubjectState::Revoked;
                count += 1;
            }
        }
        count
    }
}

fn denied(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::CapabilityDenied, message)
}

fn undeclared(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::CapabilityUndeclared, message)
}

fn revoked(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::CapabilityRevoked, message)
}
