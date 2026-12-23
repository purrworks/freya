//! Lua packages as kernel plugins, their realms and their callable services.

use std::future::Future;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_kernel::{
    ActivationHandle, Effect, EventEnvelope, EventHandlerContext, EventKey, Generation,
    KernelError, Plugin, PluginContext, PluginDescriptor, PluginFactory, PluginFuture, PluginId,
    PluginVersion, ScopeId, ServiceKey, SubscriptionScope,
};

use freya_lua_host::{
    CallContext, CallbackId, Cancellation, HostValue, LuaBackendHookMode,
    LuaBackendHookRegistration, LuaEventMode, LuaEventRegistration, LuaEventScope, LuaHost,
    LuaHostError, LuaHostErrorCode, LuaPromptSectionRegistration, LuaViewRegistration, RealmFuture,
    RealmHandle, ValueLimits,
};

use crate::capability::{CapabilityAuthority, CapabilitySubject};
use crate::interaction::InteractionCoordinator;
use crate::jobs::JobCoordinator;
use crate::lua::package::LuaPackage;
use crate::lua::tool::{tool_definition, LuaTool, LuaToolSource};
use crate::runtime::{activation_generation_token, RealmBlockRegistry};
use crate::ui::{LuaPackageRole, UiCoordinator};

/// The stable adapter name the Lua host reports when it maps one of its
/// failures into a kernel error.
pub const LUA_HOST_ADAPTER: &str = "lua-host";

/// One Lua-provided service endpoint.
///
/// A consumer resolves it with a [`ServiceKey`] whose name matches the
/// package's `provides` declaration and whose type is `dyn LuaService`. The
/// callback runs on its owning realm; the caller keeps its lease for as long
/// as it holds the resolved value.
pub trait LuaService: Send + Sync {
    /// Calls the Lua service callback with a bounded argument value.
    fn call(
        &self,
        arguments: HostValue,
        context: &CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>>;
}

/// The Lua runtime shared by one plugin activation.
pub struct LuaPackageRuntime {
    realm: RealmHandle,
    commands: BTreeMap<String, CallbackId>,
    views: BTreeMap<String, LuaViewRegistration>,
    actions: BTreeMap<String, BTreeMap<String, CallbackId>>,
    prompt_sections: BTreeMap<String, LuaPromptSectionRegistration>,
    backend_hooks: Vec<LuaBackendHookRegistration>,
    scope_id: ScopeId,
    provider_scope_id: ScopeId,
    plugin: PluginId,
    generation: Generation,
    base_context: CallContext,
    value_limits: ValueLimits,
    activation: ActivationHandle,
    active: AtomicBool,
    realm_blocks: Option<Arc<RealmBlockRegistry>>,
}

struct LuaRuntimeRegistrations {
    commands: BTreeMap<String, CallbackId>,
    views: BTreeMap<String, LuaViewRegistration>,
    actions: BTreeMap<String, BTreeMap<String, CallbackId>>,
    prompt_sections: BTreeMap<String, LuaPromptSectionRegistration>,
    backend_hooks: Vec<LuaBackendHookRegistration>,
    scope_id: ScopeId,
    provider_scope_id: ScopeId,
    realm_blocks: Option<Arc<RealmBlockRegistry>>,
}

impl LuaPackageRuntime {
    fn new(
        realm: RealmHandle,
        registrations: LuaRuntimeRegistrations,
        plugin: PluginId,
        generation: Generation,
        base_context: CallContext,
        value_limits: ValueLimits,
        activation: ActivationHandle,
    ) -> Self {
        Self {
            realm,
            commands: registrations.commands,
            views: registrations.views,
            actions: registrations.actions,
            prompt_sections: registrations.prompt_sections,
            backend_hooks: registrations.backend_hooks,
            scope_id: registrations.scope_id,
            provider_scope_id: registrations.provider_scope_id,
            realm_blocks: registrations.realm_blocks,
            plugin,
            generation,
            base_context,
            value_limits,
            activation,
            active: AtomicBool::new(true),
        }
    }

    /// Returns whether this runtime's realm is currently blocked in a
    /// synchronous cross-realm wait.
    pub(crate) fn realm_is_blocked(&self) -> bool {
        self.realm_blocks
            .as_ref()
            .is_some_and(|blocks| blocks.is_blocked(&self.plugin))
    }

    /// Returns the plugin identity that owns this runtime.
    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin
    }

    /// Returns the activation generation that owns this runtime.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns whether this runtime still accepts callbacks.
    ///
    /// A runtime that finished loading but whose activation has not committed
    /// yet is not active: its staged services, UI descriptors and tool listing
    /// must stay invisible until the kernel publishes the activation.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
            && self.activation.is_live()
            && !self.realm.is_closed()
            && !self.realm.is_failed()
    }

    pub(crate) fn is_deactivated(&self) -> bool {
        !self.is_active()
    }

    pub(crate) fn is_on_owner_thread(&self) -> bool {
        self.realm.is_owner_thread()
    }

    /// Returns the activation's private kernel scope identity.
    pub(crate) const fn private_scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the provider kernel scope identity the activation targets.
    pub(crate) const fn provider_scope_id(&self) -> ScopeId {
        self.provider_scope_id
    }

    /// Returns the Rust-owned callback context for host-invoked callbacks.
    ///
    /// The context inherits the activation's app, instance and plugin identity
    /// but never a caller-supplied run identity; each invocation gets a fresh
    /// cancellation token so one host call cannot cancel another.
    pub(crate) fn callback_context(&self) -> CallContext {
        self.base_context
            .clone()
            .with_cancellation(Cancellation::new())
    }

    /// Returns the prompt sections registered by this active runtime in
    /// deterministic order: ascending priority, then ascending section id.
    ///
    /// A runtime that has not committed, was deactivated or whose realm
    /// closed reports no sections, so staged contributions stay invisible
    /// until the kernel publishes the activation and disappear on revoke.
    pub fn prompt_section_registrations(&self) -> Vec<LuaPromptSectionRegistration> {
        if !self.is_active() {
            return Vec::new();
        }
        let mut sections: Vec<_> = self.prompt_sections.values().cloned().collect();
        sections.sort_by(|left, right| {
            left.priority
                .cmp(&right.priority)
                .then_with(|| left.id.cmp(&right.id))
        });
        sections
    }

    /// Returns the backend hooks registered for one exact name and mode in
    /// deterministic order: ascending priority, then registration order.
    ///
    /// A runtime that has not committed, was deactivated or whose realm
    /// closed reports no hooks.
    pub fn backend_hook_registrations(
        &self,
        name: &str,
        mode: LuaBackendHookMode,
    ) -> Vec<LuaBackendHookRegistration> {
        if !self.is_active() {
            return Vec::new();
        }
        let mut hooks: Vec<_> = self
            .backend_hooks
            .iter()
            .filter(|hook| hook.name == name && hook.mode == mode)
            .cloned()
            .collect();
        hooks.sort_by(|left, right| {
            left.priority
                .cmp(&right.priority)
                .then_with(|| left.callback.cmp(&right.callback))
        });
        hooks
    }

    /// Returns the public command names the package registered.
    pub fn command_names(&self) -> Vec<String> {
        self.commands.keys().cloned().collect()
    }

    /// Returns the view ids registered by this active runtime.
    ///
    /// A runtime that has not committed, has been deactivated or whose realm
    /// closed reports no views, so staged descriptors never appear before the
    /// kernel publishes the activation.
    pub fn view_ids(&self) -> Vec<String> {
        if !self.is_active() {
            return Vec::new();
        }
        self.views.keys().cloned().collect()
    }

    /// Returns the staged view descriptor for `view_id`.
    ///
    /// Returns `None` when the runtime is not active or no view registered
    /// that id.
    pub fn view_registration(&self, view_id: &str) -> Option<LuaViewRegistration> {
        if !self.is_active() {
            return None;
        }
        self.views.get(view_id).cloned()
    }

    /// Returns the action names registered for `view_id` in sorted order.
    ///
    /// A runtime that is not active or a view with no registered action
    /// returns an empty list.
    pub fn action_names(&self, view_id: &str) -> Vec<String> {
        if !self.is_active() {
            return Vec::new();
        }
        self.actions
            .get(view_id)
            .map(|actions| actions.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Invokes one public app command.
    ///
    /// # Errors
    ///
    /// The command is unknown, the runtime was unloaded or the Lua callback
    /// failed.
    pub fn invoke_command(
        &self,
        name: &str,
        arguments: HostValue,
        context: &CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        let callback = match self.commands.get(name) {
            Some(callback) => *callback,
            None => {
                return RealmFuture::ready(Err(LuaHostError::new(
                    LuaHostErrorCode::CallbackNotFound,
                    format!("the Lua package has no command `{name}`"),
                )))
            }
        };
        self.call_callback(callback, arguments, context.clone())
    }

    /// Renders one registered view by invoking its Lua callback.
    ///
    /// The callback runs on the realm owner thread and returns only a bounded
    /// [`HostValue`] tree. An inactive or unloaded runtime reports
    /// [`LuaHostErrorCode::RealmClosed`], an unknown view reports
    /// [`LuaHostErrorCode::UiViewNotFound`] and a Lua error or invalid return
    /// value reports [`LuaHostErrorCode::UiViewFailed`]. All checks happen
    /// before the realm is touched.
    pub fn render_view(
        &self,
        view_id: &str,
        arguments: HostValue,
        context: &CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        if let Err(error) = self.ensure_active() {
            return RealmFuture::ready(Err(error));
        }
        let callback = match self.views.get(view_id) {
            Some(view) => view.callback,
            None => {
                return RealmFuture::ready(Err(LuaHostError::new(
                    LuaHostErrorCode::UiViewNotFound,
                    format!("the Lua package has no view `{view_id}`"),
                )))
            }
        };
        if let Err(error) = ensure_uncancelled(context) {
            return RealmFuture::ready(Err(error));
        }
        self.realm.render_view(callback, arguments, context.clone())
    }

    /// Invokes one registered UI action by its view id and action name.
    ///
    /// The callback runs on the realm owner thread and returns only a bounded
    /// [`HostValue`] result. An inactive or unloaded runtime reports
    /// [`LuaHostErrorCode::RealmClosed`], an unknown view reports
    /// [`LuaHostErrorCode::UiViewNotFound`], an unknown action reports
    /// [`LuaHostErrorCode::UiActionNotFound`] and a Lua error or invalid return
    /// value reports [`LuaHostErrorCode::UiActionFailed`]. An argument payload
    /// outside the realm [`ValueLimits`] reports
    /// [`LuaHostErrorCode::ValueLimitExceeded`] or
    /// [`LuaHostErrorCode::ValueInvalid`] without running the callback. All
    /// checks happen before the realm is touched.
    pub fn invoke_ui_action(
        &self,
        view_id: &str,
        action: &str,
        arguments: HostValue,
        context: &CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        if let Err(error) = self.ensure_active() {
            return RealmFuture::ready(Err(error));
        }
        if !self.views.contains_key(view_id) {
            return RealmFuture::ready(Err(LuaHostError::new(
                LuaHostErrorCode::UiViewNotFound,
                format!("the Lua package has no view `{view_id}`"),
            )));
        }
        let callback = match self
            .actions
            .get(view_id)
            .and_then(|actions| actions.get(action))
        {
            Some(callback) => *callback,
            None => {
                return RealmFuture::ready(Err(LuaHostError::new(
                    LuaHostErrorCode::UiActionNotFound,
                    format!("the Lua package has no action `{action}` for view `{view_id}`"),
                )))
            }
        };
        if let Err(error) = ensure_uncancelled(context) {
            return RealmFuture::ready(Err(error));
        }
        if let Err(error) = arguments.validate(&self.value_limits) {
            return RealmFuture::ready(Err(error));
        }
        self.realm
            .invoke_ui_action(callback, arguments, context.clone())
    }

    fn ensure_active(&self) -> Result<(), LuaHostError> {
        if self.is_active() {
            Ok(())
        } else {
            Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the Lua package runtime is no longer active",
            ))
        }
    }

    pub(crate) fn call_callback(
        &self,
        callback: CallbackId,
        arguments: HostValue,
        context: CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        if let Err(error) = self.ensure_active() {
            return RealmFuture::ready(Err(error));
        }
        if let Err(error) = ensure_uncancelled(&context) {
            return RealmFuture::ready(Err(error));
        }
        self.realm.call_callback(callback, arguments, context)
    }

    /// Releases a one-shot job work callback from the realm callback registry.
    ///
    /// The release is queued on the realm owner thread and never blocks or
    /// fails the job lifecycle; a closed realm drops its callback registry
    /// already and reports a structured error that the caller ignores.
    pub(crate) fn release_callback(&self, callback: CallbackId) {
        let _released = self.realm.release_callback(callback);
    }

    pub(crate) fn dispatch_event(
        &self,
        callback: CallbackId,
        event: LuaEvent,
        context: Option<CallContext>,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        let mut value = BTreeMap::new();
        let _previous = value.insert("name".to_owned(), HostValue::String(event.name));
        let _previous = value.insert("payload".to_owned(), event.payload);
        let _previous = value.insert(
            "scope".to_owned(),
            HostValue::String(event.scope_id.to_string()),
        );
        if let Some(owner) = event.owner {
            let _previous = value.insert("owner".to_owned(), HostValue::String(owner.to_string()));
        }
        if let Some(generation) = event.generation {
            let _previous = value.insert(
                "generation".to_owned(),
                HostValue::String(generation.to_string()),
            );
        }
        let sequence = i64::try_from(event.sequence).unwrap_or(i64::MAX);
        let _previous = value.insert("sequence".to_owned(), HostValue::Integer(sequence));
        let context = match context {
            Some(context) => context,
            None => self
                .base_context
                .clone()
                .with_cancellation(Cancellation::new()),
        };
        self.call_callback(callback, HostValue::Map(value), context)
    }

    fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
    }
}

impl std::fmt::Debug for LuaPackageRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LuaPackageRuntime")
            .field("plugin", &self.plugin)
            .field("generation", &self.generation)
            .field("commands", &self.commands.keys())
            .field("active", &self.is_active())
            .finish()
    }
}

pub(crate) struct LuaEvent {
    pub(crate) name: String,
    pub(crate) payload: HostValue,
    pub(crate) scope_id: ScopeId,
    pub(crate) owner: Option<freya_kernel::OwnerId>,
    pub(crate) generation: Option<Generation>,
    pub(crate) sequence: u64,
}

struct LuaServiceHandle {
    runtime: Arc<LuaPackageRuntime>,
    callback: CallbackId,
}

impl LuaService for LuaServiceHandle {
    fn call(
        &self,
        arguments: HostValue,
        context: &CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        self.runtime
            .call_callback(self.callback, arguments, context.clone())
    }
}

/// A factory that mounts one [`LuaPackage`] as a kernel plugin.
pub struct LuaPluginFactory {
    host: Arc<LuaHost>,
    package: LuaPackage,
    descriptor: PluginDescriptor,
    tool_source: Option<Arc<LuaToolSource>>,
    base_context: CallContext,
    ui_coordinator: Option<Arc<UiCoordinator>>,
    ui_role: LuaPackageRole,
    interaction_coordinator: Option<Arc<InteractionCoordinator>>,
    job_coordinator: Option<Arc<JobCoordinator>>,
    capability_authority: Option<Arc<CapabilityAuthority>>,
    realm_blocks: Option<Arc<RealmBlockRegistry>>,
    runtime: Arc<Mutex<RuntimeSlot>>,
}

#[derive(Default)]
struct RuntimeSlot {
    runtimes: BTreeMap<Generation, Arc<LuaPackageRuntime>>,
}

impl RuntimeSlot {
    fn set(&mut self, generation: Generation, runtime: Arc<LuaPackageRuntime>) {
        let _previous = self.runtimes.insert(generation, runtime);
    }

    fn clear(&mut self, generation: Generation) {
        if let Some(runtime) = self.runtimes.remove(&generation) {
            runtime.deactivate();
        }
    }

    /// Returns the newest runtime a caller may use.
    ///
    /// A generation that finished loading but whose activation has not
    /// committed is not active, so a reload keeps serving the previous
    /// generation until the new one commits. The tracked newest runtime is the
    /// fallback once nothing is active, which preserves the structured
    /// `REALM_CLOSED` error for a stopped package.
    fn current(&self) -> Option<Arc<LuaPackageRuntime>> {
        self.runtimes
            .values()
            .rev()
            .find(|runtime| runtime.is_active())
            .cloned()
            .or_else(|| self.runtimes.values().next_back().cloned())
    }
}

impl LuaPluginFactory {
    /// Creates a factory for `package` on `host`.
    ///
    /// Each activation starts its realm with the package's explicit
    /// [`LuaPackage::trust_mode`], which defaults to App Managed.
    pub fn new(host: Arc<LuaHost>, package: LuaPackage) -> Self {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from_name(package.id().clone()),
            PluginVersion::from_name(package.version().as_str().to_owned()),
        );
        for name in package.provides() {
            descriptor = descriptor.provide(ServiceKey::<dyn LuaService>::from_name(name.clone()));
        }
        for name in package.requires() {
            descriptor = descriptor.require(ServiceKey::<dyn LuaService>::from_name(name.clone()));
        }
        for name in package.optional_requires() {
            descriptor =
                descriptor.optional_require(ServiceKey::<dyn LuaService>::from_name(name.clone()));
        }
        Self {
            host,
            package,
            descriptor,
            tool_source: None,
            base_context: CallContext::new(),
            ui_coordinator: None,
            ui_role: LuaPackageRole::PrivatePlugin,
            interaction_coordinator: None,
            job_coordinator: None,
            capability_authority: None,
            realm_blocks: None,
            runtime: Arc::new(Mutex::new(RuntimeSlot::default())),
        }
    }

    /// Shares the instance's blocked-realm registry with the package runtime.
    pub(crate) fn with_realm_blocks(mut self, blocks: Arc<RealmBlockRegistry>) -> Self {
        self.realm_blocks = Some(blocks);
        self
    }

    /// Publishes the package's Lua tools through `source`.
    pub fn with_tool_source(mut self, source: Arc<LuaToolSource>) -> Self {
        self.tool_source = Some(source);
        self
    }

    /// Supplies the caller identity inherited by every package callback.
    pub fn with_context(mut self, context: CallContext) -> Self {
        self.base_context = context;
        self
    }

    /// Connects the factory to its app instance UI coordinator and package
    /// role.
    ///
    /// The runtime composition root calls this for every app and private
    /// plugin factory it mounts. Activation then claims its staged view
    /// contributions under the closed slot and duplicate policy; the effect
    /// group releases those claims and removes committed views when the
    /// activation unloads or rolls back. A directly constructed factory keeps
    /// no UI coordinator and only stages its Lua descriptors.
    pub(crate) fn with_ui_coordinator(
        mut self,
        coordinator: Arc<UiCoordinator>,
        role: LuaPackageRole,
    ) -> Self {
        self.ui_coordinator = Some(coordinator);
        self.ui_role = role;
        self
    }

    /// Connects the factory to its app instance interaction coordinator.
    ///
    /// The runtime composition root calls this for every app and private
    /// plugin factory it mounts. Activation adds an effect that revokes the
    /// pending interaction requests bound to that activation generation when
    /// it unloads, reloads or rolls back, so an approval dialog never outlives
    /// the plugin activation that requested it.
    pub(crate) fn with_interaction_coordinator(
        mut self,
        coordinator: Arc<InteractionCoordinator>,
    ) -> Self {
        self.interaction_coordinator = Some(coordinator);
        self
    }

    /// Connects the factory to the app instance job coordinator.
    ///
    /// The runtime composition root calls this for every app and private
    /// plugin factory it mounts. Activation adds an effect that cancels and
    /// removes the jobs bound to that activation generation when it unloads,
    /// reloads or rolls back, so background work never outlives the plugin
    /// activation that submitted it.
    pub(crate) fn with_job_coordinator(mut self, coordinator: Arc<JobCoordinator>) -> Self {
        self.job_coordinator = Some(coordinator);
        self
    }

    /// Connects the factory to the runtime capability broker.
    ///
    /// The runtime composition root calls this for every app and private
    /// plugin factory it mounts. Activation adds an effect that revokes the
    /// exact activation subject when the plugin unloads, reloads or rolls back,
    /// so a declaration or host approval never outlives its activation
    /// generation. A directly constructed factory keeps no broker authority.
    pub(crate) fn with_capability_authority(mut self, authority: Arc<CapabilityAuthority>) -> Self {
        self.capability_authority = Some(authority);
        self
    }

    /// Returns the newest usable generation's runtime, if this package is loaded.
    ///
    /// A reload keeps the previous generation's runtime serving while the new
    /// one loads; the new runtime answers only after the kernel commits its
    /// activation, and the old one stops on the reload's drain.
    pub fn package_runtime(&self) -> Option<Arc<LuaPackageRuntime>> {
        lock(&self.runtime).current()
    }

    /// Returns the package runtime for one exact activation generation while it
    /// is still active.
    ///
    /// An unloaded, failed or deactivated generation has no active runtime, so
    /// a stale generation binding cannot reach a realm even while the package
    /// has a newer active generation.
    pub(crate) fn active_runtime_for_generation(
        &self,
        generation: Generation,
    ) -> Option<Arc<LuaPackageRuntime>> {
        lock(&self.runtime)
            .runtimes
            .get(&generation)
            .filter(|runtime| runtime.is_active())
            .cloned()
    }

    /// Returns the package this factory mounts.
    pub fn package(&self) -> &LuaPackage {
        &self.package
    }

    /// Builds a replacement factory for `package` that shares this factory's
    /// runtime slot and host wiring.
    ///
    /// The runtime hot reload path uses this to create a new generation of the
    /// same package while the old generation's factory stays installed until
    /// the kernel publishes the new activation. Sharing the runtime slot means
    /// every reader of the old factory resolves the newest live generation
    /// immediately after publication, and a failed load leaves the old
    /// generation as the only live runtime in the slot.
    pub(crate) fn reload_factory(&self, package: LuaPackage) -> Self {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from_name(package.id().clone()),
            PluginVersion::from_name(package.version().as_str().to_owned()),
        );
        for name in package.provides() {
            descriptor = descriptor.provide(ServiceKey::<dyn LuaService>::from_name(name.clone()));
        }
        for name in package.requires() {
            descriptor = descriptor.require(ServiceKey::<dyn LuaService>::from_name(name.clone()));
        }
        for name in package.optional_requires() {
            descriptor =
                descriptor.optional_require(ServiceKey::<dyn LuaService>::from_name(name.clone()));
        }
        Self {
            host: Arc::clone(&self.host),
            package,
            descriptor,
            tool_source: self.tool_source.clone(),
            base_context: self.base_context.clone(),
            ui_coordinator: self.ui_coordinator.clone(),
            ui_role: self.ui_role,
            interaction_coordinator: self.interaction_coordinator.clone(),
            job_coordinator: self.job_coordinator.clone(),
            capability_authority: self.capability_authority.clone(),
            realm_blocks: self.realm_blocks.clone(),
            runtime: Arc::clone(&self.runtime),
        }
    }
}

impl PluginFactory for LuaPluginFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(LuaPlugin {
            descriptor: self.descriptor.clone(),
            package: self.package.clone(),
            host: Arc::clone(&self.host),
            tool_source: self.tool_source.clone(),
            base_context: self.base_context.clone(),
            ui_coordinator: self.ui_coordinator.clone(),
            ui_role: self.ui_role,
            interaction_coordinator: self.interaction_coordinator.clone(),
            job_coordinator: self.job_coordinator.clone(),
            capability_authority: self.capability_authority.clone(),
            realm_blocks: self.realm_blocks.clone(),
            runtime: Arc::clone(&self.runtime),
            generation: None,
        }))
    }
}

impl std::fmt::Debug for LuaPluginFactory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LuaPluginFactory")
            .field("package", &self.package.id().as_str())
            .field("descriptor", &self.descriptor)
            .finish_non_exhaustive()
    }
}

struct LuaPlugin {
    descriptor: PluginDescriptor,
    package: LuaPackage,
    host: Arc<LuaHost>,
    tool_source: Option<Arc<LuaToolSource>>,
    base_context: CallContext,
    ui_coordinator: Option<Arc<UiCoordinator>>,
    ui_role: LuaPackageRole,
    interaction_coordinator: Option<Arc<InteractionCoordinator>>,
    job_coordinator: Option<Arc<JobCoordinator>>,
    capability_authority: Option<Arc<CapabilityAuthority>>,
    realm_blocks: Option<Arc<RealmBlockRegistry>>,
    runtime: Arc<Mutex<RuntimeSlot>>,
    generation: Option<Generation>,
}

impl LuaPlugin {
    async fn activate(&mut self, context: PluginContext) -> Result<(), KernelError> {
        self.package.validate().map_err(adapter_failure)?;
        let generation = context.generation();
        let plugin_id = context.plugin_id();
        let base_context = self
            .base_context
            .clone()
            .with_plugin(plugin_id.as_str())
            .with_activation_generation(activation_generation_token(generation))
            .with_cancellation(Cancellation::new());

        let realm = self
            .host
            .start_realm_with_trust(self.package.trust_mode())
            .map_err(adapter_failure)?;
        let revoke_realm = realm.clone();
        let cleanup_realm = realm.clone();
        context.effect_group().add(Effect::new(
            "lua realm",
            move || revoke_realm.close(),
            move || {
                Box::pin(async move {
                    cleanup_realm.shutdown();
                    Ok::<(), KernelError>(())
                })
            },
        ))?;

        let batch = realm
            .load(self.package.source(), base_context.clone())
            .await
            .map_err(adapter_failure)?;
        if let Some(coordinator) = &self.ui_coordinator {
            coordinator.claim_activation(crate::ui::ClaimActivation {
                plugin_id: &plugin_id,
                generation,
                scope_id: context.provider_scope_id(),
                activation: Some(context.activation()),
                role: self.ui_role,
                views: &batch.views,
                actions: &batch.actions,
            })?;
            let revoke_coordinator = Arc::clone(coordinator);
            let revoke_plugin = plugin_id.clone();
            let effect = Effect::new(
                "lua ui contributions",
                move || {
                    revoke_coordinator.release_activation(&revoke_plugin, generation);
                },
                || Box::pin(async { Ok::<(), KernelError>(()) }),
            );
            if let Err(error) = context.effect_group().add(effect) {
                coordinator.release_activation(&plugin_id, generation);
                return Err(error);
            }
        }
        if let Some(coordinator) = &self.interaction_coordinator {
            let revoke_coordinator = Arc::clone(coordinator);
            let revoke_plugin = plugin_id.clone();
            let effect = Effect::new(
                "lua interaction requests",
                move || {
                    let _revoked = revoke_coordinator.revoke_plugin_generation(
                        &revoke_plugin,
                        generation,
                        "the plugin activation ended before the interaction was answered",
                    );
                },
                || Box::pin(async { Ok::<(), KernelError>(()) }),
            );
            context.effect_group().add(effect)?;
        }
        if let Some(coordinator) = &self.job_coordinator {
            let revoke_coordinator = Arc::clone(coordinator);
            let revoke_plugin = plugin_id.clone();
            let effect = Effect::new(
                "lua jobs",
                move || {
                    revoke_coordinator.revoke_plugin_generation(
                        &revoke_plugin,
                        generation,
                        "the plugin activation ended before the job completed",
                    );
                },
                || Box::pin(async { Ok::<(), KernelError>(()) }),
            );
            context.effect_group().add(effect)?;
        }
        if let Some(authority) = &self.capability_authority {
            let subject = CapabilitySubject::from_call_context(
                &base_context,
                generation,
                context.provider_scope_id(),
            )
            .map_err(|error| {
                KernelError::adapter_failed(
                    "capability-broker",
                    error.code().as_str(),
                    error.message(),
                )
            })?;
            let revoke_authority = Arc::clone(authority);
            let revoke_subject = subject.clone();
            let effect = Effect::new(
                "lua capabilities",
                move || {
                    let _revoked = revoke_authority.revoke_subject(&revoke_subject);
                },
                || Box::pin(async { Ok::<(), KernelError>(()) }),
            );
            context.effect_group().add(effect)?;
            // A manifest capability declaration is a request only: binding it
            // to this live activation subject lets the host approve the exact
            // declared storage/network/process grants, while never granting
            // authority without an explicit host approval. Inline packages
            // without a manifest declare capabilities only through the
            // host-only `RuntimeHandle::declare_plugin_capabilities` API.
            if let Some(manifest) = self.package.manifest() {
                let declaration = manifest.capabilities().clone();
                if !declaration.is_empty() {
                    authority.declare(&subject, declaration).map_err(|error| {
                        KernelError::adapter_failed(
                            "capability-broker",
                            error.code().as_str(),
                            error.message(),
                        )
                    })?;
                }
            }
        }
        let scope_id = context.scope_id();
        let provider_scope_id = context.provider_scope_id();
        let commands = batch
            .commands
            .into_iter()
            .map(|registration| (registration.name, registration.callback))
            .collect::<BTreeMap<_, _>>();
        let views = batch
            .views
            .into_iter()
            .map(|registration| (registration.id.clone(), registration))
            .collect::<BTreeMap<_, _>>();
        let mut actions: BTreeMap<String, BTreeMap<String, CallbackId>> = BTreeMap::new();
        for registration in batch.actions {
            let _previous = actions
                .entry(registration.view_id)
                .or_default()
                .insert(registration.name, registration.callback);
        }
        let prompt_sections = batch
            .prompt_sections
            .into_iter()
            .map(|registration| (registration.id.clone(), registration))
            .collect::<BTreeMap<_, _>>();
        let runtime = Arc::new(LuaPackageRuntime::new(
            realm,
            LuaRuntimeRegistrations {
                commands,
                views,
                actions,
                prompt_sections,
                backend_hooks: batch.hooks,
                scope_id,
                provider_scope_id,
                realm_blocks: self.realm_blocks.clone(),
            },
            plugin_id.clone(),
            generation,
            base_context.clone(),
            self.host.limits().value_limits,
            context.activation(),
        ));
        lock(&self.runtime).set(generation, Arc::clone(&runtime));
        self.generation = Some(generation);

        if let Some(source) = &self.tool_source {
            source.revoke(generation);
            let revoke_source = Arc::clone(source);
            context.effect_group().add(Effect::new(
                "lua tools",
                move || revoke_source.revoke(generation),
                || Box::pin(async { Ok::<(), KernelError>(()) }),
            ))?;
        }

        for registration in batch.services {
            let handle = Arc::new(LuaServiceHandle {
                runtime: Arc::clone(&runtime),
                callback: registration.callback,
            });
            let _registered = context.register(
                ServiceKey::<dyn LuaService>::from_name(registration.name),
                handle,
            )?;
        }

        for registration in batch.events {
            subscribe_event(&context, &runtime, &base_context, registration)?;
        }

        if let Some(source) = &self.tool_source {
            for registration in batch.tools {
                let definition = tool_definition(
                    &registration.name,
                    &registration.description,
                    registration.input_schema,
                )
                .map_err(adapter_failure)?;
                let tool = Arc::new(
                    LuaTool::new(
                        definition,
                        Arc::clone(&runtime),
                        registration.callback,
                        base_context.clone(),
                        self.host.limits().value_limits,
                    )
                    .map_err(adapter_failure)?,
                );
                source.register(generation, tool);
            }
        }

        Ok(())
    }
}

impl Plugin for LuaPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        Box::pin(async move {
            let generation = context.generation();
            let result = self.activate(context).await;
            if result.is_err() {
                lock(&self.runtime).clear(generation);
            }
            result
        })
    }

    fn stop<'a>(&'a mut self) -> PluginFuture<'a> {
        Box::pin(async move {
            if let Some(generation) = self.generation {
                lock(&self.runtime).clear(generation);
                if let Some(source) = &self.tool_source {
                    source.revoke(generation);
                }
            }
            Ok(())
        })
    }
}

fn subscribe_event(
    context: &PluginContext,
    runtime: &Arc<LuaPackageRuntime>,
    base_context: &CallContext,
    registration: LuaEventRegistration,
) -> Result<(), KernelError> {
    let event_name = registration.name.clone();
    let callback = registration.callback;
    let target = match registration.scope {
        LuaEventScope::Instance => SubscriptionScope::Subtree(context.provider_scope_id()),
        LuaEventScope::Local => SubscriptionScope::Exact(context.scope_id()),
    };
    match registration.mode {
        LuaEventMode::Notify => {
            let key = EventKey::<HostValue>::notify_named(registration.name);
            let handler_runtime = Arc::clone(runtime);
            let handler_context = base_context.clone();
            let _subscription =
                context.subscribe_notify_in(key, target, move |envelope, handler| {
                    dispatch_notify(
                        Arc::clone(&handler_runtime),
                        callback,
                        event_name.clone(),
                        envelope,
                        handler,
                        handler_context.clone(),
                    )
                })?;
        }
        LuaEventMode::Transform => {
            let key = EventKey::<HostValue>::transform_named(registration.name);
            let handler_runtime = Arc::clone(runtime);
            let handler_context = base_context.clone();
            let _subscription =
                context.subscribe_transform_in(key, target, move |envelope, handler| {
                    dispatch_transform(
                        Arc::clone(&handler_runtime),
                        callback,
                        event_name.clone(),
                        envelope,
                        handler,
                        handler_context.clone(),
                    )
                })?;
        }
        LuaEventMode::Intercept => {
            let key = EventKey::<HostValue>::intercept_named(registration.name);
            let handler_runtime = Arc::clone(runtime);
            let handler_context = base_context.clone();
            let _subscription =
                context.subscribe_intercept_in(key, target, move |envelope, handler| {
                    dispatch_intercept(
                        Arc::clone(&handler_runtime),
                        callback,
                        event_name.clone(),
                        envelope,
                        handler,
                        handler_context.clone(),
                    )
                })?;
        }
    }
    Ok(())
}

fn dispatch_notify(
    runtime: Arc<LuaPackageRuntime>,
    callback: CallbackId,
    event_name: String,
    envelope: EventEnvelope<HostValue>,
    handler: EventHandlerContext,
    base_context: CallContext,
) -> freya_kernel::NotifyHandlerFuture {
    Box::pin(async move {
        let _value = run_event_callback(
            runtime,
            callback,
            event_name,
            envelope,
            handler,
            base_context,
        )
        .await?;
        Ok(())
    })
}

fn dispatch_transform(
    runtime: Arc<LuaPackageRuntime>,
    callback: CallbackId,
    event_name: String,
    envelope: EventEnvelope<HostValue>,
    handler: EventHandlerContext,
    base_context: CallContext,
) -> freya_kernel::TransformHandlerFuture<HostValue> {
    Box::pin(async move {
        let value = run_event_callback(
            runtime,
            callback,
            event_name,
            envelope,
            handler,
            base_context,
        )
        .await?;
        Ok(Arc::new(value))
    })
}

fn dispatch_intercept(
    runtime: Arc<LuaPackageRuntime>,
    callback: CallbackId,
    event_name: String,
    envelope: EventEnvelope<HostValue>,
    handler: EventHandlerContext,
    base_context: CallContext,
) -> freya_kernel::InterceptHandlerFuture<HostValue> {
    let original = (**envelope.payload()).clone();
    Box::pin(async move {
        let value = run_event_callback(
            runtime,
            callback,
            event_name,
            envelope,
            handler,
            base_context,
        )
        .await?;
        parse_intercept_decision(value, original).map_err(adapter_failure)
    })
}

async fn run_event_callback(
    runtime: Arc<LuaPackageRuntime>,
    callback: CallbackId,
    event_name: String,
    envelope: EventEnvelope<HostValue>,
    handler: EventHandlerContext,
    base_context: CallContext,
) -> Result<HostValue, KernelError> {
    if runtime.realm_is_blocked() {
        return Err(adapter_failure(LuaHostError::new(
            LuaHostErrorCode::EventRejected,
            format!(
                "an event callback for plugin {} would deadlock against its blocked realm",
                runtime.plugin_id()
            ),
        )));
    }
    let payload = (**envelope.payload()).clone();
    let scope_id = envelope.scope_id();
    let owner = envelope.owner_id();
    let generation = envelope.generation();
    let sequence = envelope.sequence();
    let local_cancellation = freya_lua_host::Cancellation::new();
    let context = base_context.with_cancellation(local_cancellation.clone());
    let kernel_cancellation = handler.cancellation().cloned();
    let event = LuaEvent {
        name: event_name,
        payload,
        scope_id,
        owner,
        generation,
        sequence,
    };
    let dispatch = runtime.dispatch_event(callback, event, Some(context));
    let result = match kernel_cancellation {
        Some(kernel_cancellation) => {
            let mut dispatch = Box::pin(dispatch);
            let mut cancel = Box::pin(kernel_cancellation.cancelled());
            std::future::poll_fn(|context| {
                if cancel.as_mut().poll(context).is_ready() {
                    local_cancellation.cancel();
                }
                dispatch.as_mut().poll(context)
            })
            .await
        }
        None => dispatch.await,
    };
    result.map_err(adapter_failure)
}

/// Parses the closed table an intercept handler returns.
///
/// Allowed fields are `stop` (optional boolean, default false) and `payload`
/// (optional replacement payload; omitted keeps the current payload). Unknown
/// fields and wrong value types fail the intercept handler instead of guessing.
fn parse_intercept_decision(
    value: HostValue,
    original: HostValue,
) -> Result<freya_kernel::InterceptDecision<HostValue>, LuaHostError> {
    let HostValue::Map(fields) = value else {
        return Err(LuaHostError::new(
            LuaHostErrorCode::CallbackFailed,
            "an intercept event callback must return a table with only stop and payload fields",
        ));
    };
    let mut stop = false;
    let mut payload = original;
    for (key, value) in fields {
        match key.as_str() {
            "stop" => match value {
                HostValue::Bool(value) => stop = value,
                other => {
                    let _ = other;
                    return Err(LuaHostError::new(
                        LuaHostErrorCode::CallbackFailed,
                        "an intercept `stop` field must be a boolean",
                    ));
                }
            },
            "payload" => payload = value,
            other => {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::CallbackFailed,
                    format!(
                        "unknown intercept decision field `{other}`; allowed fields are stop and payload"
                    ),
                ))
            }
        }
    }
    if stop {
        Ok(freya_kernel::InterceptDecision::Stop(Arc::new(payload)))
    } else {
        Ok(freya_kernel::InterceptDecision::Continue(Arc::new(payload)))
    }
}

fn ensure_uncancelled(context: &CallContext) -> Result<(), LuaHostError> {
    if context.is_cancelled() {
        Err(LuaHostError::new(
            LuaHostErrorCode::Cancelled,
            "the Lua callback was cancelled before it started",
        ))
    } else {
        Ok(())
    }
}

/// Maps one Lua host failure into the kernel's structured adapter failure.
///
/// The kernel wraps this in `PluginLoadFailed` with the activation's own
/// plugin identity and generation, or records it as a notify handler failure.
/// The Lua host's stable code and message survive the boundary, so a caller
/// can tell a package failure from a kernel invariant bug.
fn adapter_failure(error: LuaHostError) -> KernelError {
    KernelError::adapter_failed(LUA_HOST_ADAPTER, error.code().as_str(), error.message())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Poll, Wake, Waker};

    use freya_kernel::{Kernel, KernelName, ScopeVisibility};
    use freya_lua_host::{
        HostDispatcher, HostLlmRequest, HostLlmResponse, PackageSource, ValueLimits,
    };

    use super::*;
    use crate::capability::{
        CapabilityDeclaration, CapabilityGrant, CapabilityRequest, CapabilitySubject,
    };
    use crate::error::RuntimeErrorCode;
    use crate::identity::AppInstanceId;
    use crate::interaction::{
        ApprovalDecision, InteractionCoordinator, InteractionKind, InteractionPrompt,
    };

    struct ParkWaker(std::thread::Thread);

    impl Wake for ParkWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = Box::pin(future);
        loop {
            let waker = Waker::from(Arc::new(ParkWaker(std::thread::current())));
            let mut context = Context::from_waker(&waker);
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{label}: {error}"),
        }
    }

    fn expect_err<T, E>(result: Result<T, E>, label: &str) -> E {
        match result {
            Ok(_) => panic!("{label}: expected an error"),
            Err(error) => error,
        }
    }

    struct UnavailableDispatcher;

    impl HostDispatcher for UnavailableDispatcher {
        fn generate(
            &self,
            _request: HostLlmRequest,
            _context: &CallContext,
        ) -> Result<HostLlmResponse, LuaHostError> {
            Err(LuaHostError::new(
                LuaHostErrorCode::HostUnavailable,
                "this test dispatcher has no model provider",
            ))
        }

        fn invoke_tool(
            &self,
            _name: &str,
            _arguments: &HostValue,
            _context: &CallContext,
        ) -> Result<HostValue, LuaHostError> {
            Err(LuaHostError::new(
                LuaHostErrorCode::HostUnavailable,
                "this test dispatcher has no tool registry",
            ))
        }
    }

    fn test_host() -> Arc<LuaHost> {
        Arc::new(LuaHost::new(Arc::new(UnavailableDispatcher)))
    }

    fn reload_package(version: &'static str) -> LuaPackage {
        LuaPackage::new("lua.interaction.reload", version).with_source(PackageSource::inline(
            r#"freya.app.command("run", function() return { ready = true } end)"#,
            "@lua.interaction.reload/init.lua",
        ))
    }

    fn prompt(title: &str) -> InteractionPrompt {
        match InteractionPrompt::new(InteractionKind::Approval, title, HostValue::Null) {
            Ok(prompt) => prompt,
            Err(error) => panic!("the test prompt must be valid: {error}"),
        }
    }

    #[test]
    fn a_factory_declares_runtime_service_names() {
        let package = LuaPackage::new("pkg", "1.0.0")
            .provide("svc")
            .require("dep");
        let descriptor = PluginDescriptor::new(
            PluginId::from_name(package.id().clone()),
            PluginVersion::from_name(package.version().as_str().to_owned()),
        )
        .provide(ServiceKey::<dyn LuaService>::from_name("svc"))
        .require(ServiceKey::<dyn LuaService>::from_name("dep"));
        assert_eq!(descriptor.provides().len(), 1);
        assert_eq!(descriptor.requires().len(), 1);
        assert_eq!(descriptor.provides()[0].name(), "svc");
        assert_eq!(descriptor.requires()[0].name(), "dep");
    }

    #[test]
    fn unloading_or_reloading_a_plugin_revokes_its_pending_interactions() {
        let kernel = Kernel::new();
        let scope = expect_ok(
            kernel.scope().create_child(ScopeVisibility::Inherit),
            "create child scope",
        );
        let instance_id = AppInstanceId::from_name(KernelName::from_string(
            "freya.instance.interaction.reload".to_owned(),
        ));
        let app_id = KernelName::from_string("lua.interaction.reload".to_owned());
        let coordinator = Arc::new(InteractionCoordinator::new(
            instance_id.clone(),
            app_id.clone(),
            scope.id(),
            4,
        ));
        let plugin_id = PluginId::new("lua.interaction.reload");

        let first = Arc::new(
            LuaPluginFactory::new(test_host(), reload_package("1.0.0"))
                .with_interaction_coordinator(Arc::clone(&coordinator)),
        );
        let mounted = expect_ok(
            block_on(kernel.mount_in(scope.id(), first as Arc<dyn PluginFactory>)),
            "mount first activation",
        );
        let old_generation = mounted.generation();
        let old_subject = CapabilitySubject::new(
            app_id.clone(),
            instance_id.clone(),
            plugin_id.clone(),
            old_generation,
            scope.id(),
        );
        let old_handle = expect_ok(
            coordinator.open(
                old_subject.clone(),
                None,
                prompt("Old activation"),
                &ValueLimits::default(),
            ),
            "open old activation interaction",
        );
        let old_token = match coordinator.pending().first() {
            Some(view) => view.token(),
            None => panic!("the old activation interaction must be pending"),
        };

        let second = Arc::new(
            LuaPluginFactory::new(test_host(), reload_package("2.0.0"))
                .with_interaction_coordinator(Arc::clone(&coordinator)),
        );
        let _reload = expect_ok(
            block_on(kernel.reload_in(scope.id(), second as Arc<dyn PluginFactory>)),
            "reload the plugin",
        );
        let new_generation = match kernel.plugin_handle_in(scope.id(), &plugin_id) {
            Some(handle) => handle.generation(),
            None => panic!("the reloaded plugin must have a live handle"),
        };
        assert_ne!(new_generation, old_generation);
        assert!(coordinator.pending().is_empty());
        let error = expect_err(block_on(old_handle.wait()), "waiter after reload");
        assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled);
        let replay = expect_err(
            coordinator.resolve_token(
                old_token,
                ApprovalDecision::Approve,
                HostValue::Null,
                &ValueLimits::default(),
            ),
            "old token after reload",
        );
        assert_eq!(replay.code(), RuntimeErrorCode::InteractionRejected);
        let stale = expect_err(
            coordinator.open(
                old_subject,
                None,
                prompt("Stale generation"),
                &ValueLimits::default(),
            ),
            "stale generation after reload",
        );
        assert_eq!(stale.code(), RuntimeErrorCode::InteractionRejected);

        let new_subject = CapabilitySubject::new(
            app_id,
            instance_id,
            plugin_id.clone(),
            new_generation,
            scope.id(),
        );
        let new_handle = expect_ok(
            coordinator.open(
                new_subject,
                None,
                prompt("New activation"),
                &ValueLimits::default(),
            ),
            "open new activation interaction",
        );
        assert_eq!(coordinator.pending().len(), 1);
        let _unloaded = expect_ok(
            block_on(kernel.unload_in(scope.id(), plugin_id)),
            "unload the reloaded plugin",
        );
        assert!(coordinator.pending().is_empty());
        let error = expect_err(block_on(new_handle.wait()), "waiter after unload");
        assert_eq!(error.code(), RuntimeErrorCode::InteractionCancelled);
    }

    #[test]
    fn unloading_reloading_and_closing_a_scope_revoke_broker_grants() {
        let kernel = Kernel::new();
        let scope = expect_ok(
            kernel.scope().create_child(ScopeVisibility::Inherit),
            "create child scope",
        );
        let instance_id = AppInstanceId::from_name(KernelName::from_string(
            "freya.instance.capability.reload".to_owned(),
        ));
        let app_id = KernelName::from_string("lua.interaction.reload".to_owned());
        let plugin_id = PluginId::new("lua.interaction.reload");
        let context = CallContext::new()
            .with_app(app_id.as_str())
            .with_instance(instance_id.as_str());
        let authority = Arc::new(CapabilityAuthority::new());

        let first = Arc::new(
            LuaPluginFactory::new(test_host(), reload_package("1.0.0"))
                .with_context(context.clone())
                .with_capability_authority(Arc::clone(&authority)),
        );
        let mounted = expect_ok(
            block_on(kernel.mount_in(scope.id(), first as Arc<dyn PluginFactory>)),
            "mount first activation",
        );
        let old_generation = mounted.generation();
        let old_subject = CapabilitySubject::new(
            app_id.clone(),
            instance_id.clone(),
            plugin_id.clone(),
            old_generation,
            scope.id(),
        );
        expect_ok(
            authority.declare(
                &old_subject,
                CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
            ),
            "declare old activation",
        );
        let _grant = expect_ok(
            authority.approve(&old_subject, [CapabilityGrant::ToolCall]),
            "approve old activation",
        );
        expect_ok(
            authority.check(&old_subject, &CapabilityRequest::ToolCall),
            "old activation grant is effective",
        );

        let second = Arc::new(
            LuaPluginFactory::new(test_host(), reload_package("2.0.0"))
                .with_context(context)
                .with_capability_authority(Arc::clone(&authority)),
        );
        let _reloaded = expect_ok(
            block_on(kernel.reload_in(scope.id(), second as Arc<dyn PluginFactory>)),
            "reload the plugin",
        );
        let revoked = expect_err(
            authority.check(&old_subject, &CapabilityRequest::ToolCall),
            "old activation after reload",
        );
        assert_eq!(revoked.code(), RuntimeErrorCode::CapabilityRevoked);

        let new_generation = match kernel.plugin_handle_in(scope.id(), &plugin_id) {
            Some(handle) => handle.generation(),
            None => panic!("the reloaded plugin must have a live handle"),
        };
        assert_ne!(new_generation, old_generation);
        let new_subject =
            CapabilitySubject::new(app_id, instance_id, plugin_id, new_generation, scope.id());
        let undeclared = expect_err(
            authority.check(&new_subject, &CapabilityRequest::ToolCall),
            "reloaded activation must declare and approve again",
        );
        assert_eq!(undeclared.code(), RuntimeErrorCode::CapabilityUndeclared);

        expect_ok(
            authority.declare(
                &new_subject,
                CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
            ),
            "declare new activation",
        );
        let _grant = expect_ok(
            authority.approve(&new_subject, [CapabilityGrant::ToolCall]),
            "approve new activation",
        );
        expect_ok(
            authority.check(&new_subject, &CapabilityRequest::ToolCall),
            "new activation grant is effective",
        );

        scope.close();
        let _drained = block_on(kernel.drain_pending());
        let closed = expect_err(
            authority.check(&new_subject, &CapabilityRequest::ToolCall),
            "activation in closed scope",
        );
        assert_eq!(closed.code(), RuntimeErrorCode::CapabilityRevoked);
    }
}
