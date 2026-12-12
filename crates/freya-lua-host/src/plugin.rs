//! Lua packages as kernel plugins, their realms and their callable services.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_kernel::{
    ActivationHandle, Cancellation, Effect, EventEnvelope, EventHandlerContext, EventKey,
    Generation, KernelError, Plugin, PluginContext, PluginDescriptor, PluginFactory, PluginFuture,
    PluginId, PluginVersion, ScopeId, ServiceKey, SubscriptionScope,
};

use crate::bridge::{CallContext, HostDispatcher};
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::package::LuaPackage;
use crate::realm::{CallbackId, RealmFuture, RealmHandle, RealmLimits};
use crate::tool::{tool_definition, LuaTool, LuaToolSource};
use crate::value::HostValue;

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
    plugin: PluginId,
    generation: Generation,
    base_context: CallContext,
    activation: ActivationHandle,
    active: AtomicBool,
}

impl LuaPackageRuntime {
    fn new(
        realm: RealmHandle,
        commands: BTreeMap<String, CallbackId>,
        plugin: PluginId,
        generation: Generation,
        base_context: CallContext,
        activation: ActivationHandle,
    ) -> Self {
        Self {
            realm,
            commands,
            plugin,
            generation,
            base_context,
            activation,
            active: AtomicBool::new(true),
        }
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
    /// yet is not active: its staged services and tool listing must stay
    /// invisible until the kernel publishes the activation.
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

    /// Returns the public command names the package registered.
    pub fn command_names(&self) -> Vec<String> {
        self.commands.keys().cloned().collect()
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
                return RealmFuture::ready(crate::realm::ready_error(LuaHostError::new(
                    LuaHostErrorCode::CallbackNotFound,
                    format!("the Lua package has no command `{name}`"),
                )))
            }
        };
        self.call_callback(callback, arguments, context.clone())
    }

    pub(crate) fn call_callback(
        &self,
        callback: CallbackId,
        arguments: HostValue,
        context: CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        if !self.is_active() {
            return RealmFuture::ready(crate::realm::ready_error(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the Lua package runtime is no longer active",
            )));
        }
        if context.is_cancelled() {
            return RealmFuture::ready(crate::realm::ready_error(LuaHostError::new(
                LuaHostErrorCode::Cancelled,
                "the Lua callback was cancelled before it started",
            )));
        }
        self.realm.call_callback(callback, arguments, context)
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

/// The host that creates Lua realms and dispatches their capability calls.
#[derive(Clone)]
pub struct LuaHost {
    inner: Arc<LuaHostInner>,
}

struct LuaHostInner {
    dispatcher: Arc<dyn HostDispatcher>,
    limits: RealmLimits,
}

impl LuaHost {
    /// Creates a host with the default App Managed realm limits.
    pub fn new(dispatcher: Arc<dyn HostDispatcher>) -> Self {
        Self {
            inner: Arc::new(LuaHostInner {
                dispatcher,
                limits: RealmLimits::default(),
            }),
        }
    }

    /// Creates a host with an explicit realm budget.
    ///
    /// # Errors
    ///
    /// A budget that cannot be enforced is rejected.
    pub fn with_limits(
        dispatcher: Arc<dyn HostDispatcher>,
        limits: RealmLimits,
    ) -> Result<Self, LuaHostError> {
        limits.validate()?;
        Ok(Self {
            inner: Arc::new(LuaHostInner { dispatcher, limits }),
        })
    }

    /// Returns the default realm budget for new realms.
    pub fn limits(&self) -> RealmLimits {
        self.inner.limits
    }

    /// Starts one empty Lua realm on its own owner thread.
    pub fn start_realm(&self) -> Result<RealmHandle, LuaHostError> {
        RealmHandle::start(self.inner.limits, Arc::clone(&self.inner.dispatcher))
    }
}

/// A factory that mounts one [`LuaPackage`] as a kernel plugin.
pub struct LuaPluginFactory {
    host: Arc<LuaHost>,
    package: LuaPackage,
    descriptor: PluginDescriptor,
    tool_source: Option<Arc<LuaToolSource>>,
    base_context: CallContext,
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
        Self {
            host,
            package,
            descriptor,
            tool_source: None,
            base_context: CallContext::new(),
            runtime: Arc::new(Mutex::new(RuntimeSlot::default())),
        }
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

    /// Returns the newest usable generation's runtime, if this package is loaded.
    ///
    /// A reload keeps the previous generation's runtime serving while the new
    /// one loads; the new runtime answers only after the kernel commits its
    /// activation, and the old one stops on the reload's drain.
    pub fn package_runtime(&self) -> Option<Arc<LuaPackageRuntime>> {
        lock(&self.runtime).current()
    }

    /// Returns the package this factory mounts.
    pub fn package(&self) -> &LuaPackage {
        &self.package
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
            .with_plugin(plugin_id.clone())
            .with_cancellation(Cancellation::new());

        let realm = self.host.start_realm().map_err(adapter_failure)?;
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
        let commands = batch.commands.into_iter().collect::<BTreeMap<_, _>>();
        let runtime = Arc::new(LuaPackageRuntime::new(
            realm,
            commands,
            plugin_id.clone(),
            generation,
            base_context.clone(),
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

        for (name, callback) in batch.services {
            let handle = Arc::new(LuaServiceHandle {
                runtime: Arc::clone(&runtime),
                callback,
            });
            let _registered =
                context.register(ServiceKey::<dyn LuaService>::from_name(name), handle)?;
        }

        for (name, callback) in batch.events {
            let event_name = name.clone();
            let event_key = EventKey::<HostValue>::notify_named(name);
            let handler_runtime = Arc::clone(&runtime);
            let handler_context = base_context.clone();
            let _subscription = context.subscribe_notify_in(
                event_key,
                SubscriptionScope::Subtree(context.provider_scope_id()),
                move |envelope, handler| {
                    dispatch_notify(
                        Arc::clone(&handler_runtime),
                        callback,
                        event_name.clone(),
                        envelope,
                        handler,
                        handler_context.clone(),
                    )
                },
            )?;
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

fn dispatch_notify(
    runtime: Arc<LuaPackageRuntime>,
    callback: CallbackId,
    event_name: String,
    envelope: EventEnvelope<HostValue>,
    handler: EventHandlerContext,
    base_context: CallContext,
) -> freya_kernel::NotifyHandlerFuture {
    let payload = (**envelope.payload()).clone();
    let scope_id = envelope.scope_id();
    let owner = envelope.owner_id();
    let generation = envelope.generation();
    let sequence = envelope.sequence();
    let cancellation = handler
        .cancellation()
        .cloned()
        .map(|cancellation| base_context.clone().with_cancellation(cancellation));
    Box::pin(async move {
        let _result = runtime
            .dispatch_event(
                callback,
                LuaEvent {
                    name: event_name,
                    payload,
                    scope_id,
                    owner,
                    generation,
                    sequence,
                },
                cancellation,
            )
            .await
            .map_err(adapter_failure)?;
        Ok(())
    })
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
    use super::*;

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
}
