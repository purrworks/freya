//! App instances, runs and the composition root that binds Lua to the kernel.

use std::collections::BTreeMap;
use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_kernel::{
    Cancellation, EventKey, Kernel, KernelName, PluginFactory, PluginId, Scope, ScopeVisibility,
    ServiceKey,
};
use freya_lua_host::{
    CallContext, HostValue, LuaHost, LuaHostError, LuaPackage, LuaPackageRuntime, LuaPluginFactory,
    LuaService, LuaToolSource, RealmLimits, ValueLimits,
};
use purr_kit::inference::Provider;
use purr_kit::message::{ToolArguments, ToolDefinition, ToolName};
use purr_kit::tool::{CapSet, Registry};

use crate::dispatcher::RuntimeDispatcher;
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::executor::HostExecutor;
use crate::identity::{AppInstanceId, RunId};

/// A cancellable Lua application run.
pub type RunFuture =
    Pin<Box<dyn Future<Output = Result<RunOutcome, RuntimeError>> + Send + 'static>>;

/// The composition root that owns the kernel, the Lua host and app instances.
pub struct Runtime {
    handle: RuntimeHandle,
}

impl Runtime {
    /// Creates a runtime with the default App Managed Lua budget.
    ///
    /// The runtime starts its Tokio host executor here, so provider futures
    /// always have a real reactor even though Lua realms run on plain owner
    /// threads.
    pub fn new(provider: Provider) -> Self {
        let state = Arc::new(RuntimeState::new(
            provider,
            RealmLimits::default().value_limits,
        ));
        let lua_host = LuaHost::new(Arc::new(RuntimeDispatcher {
            state: Arc::downgrade(&state),
        }));
        Self::assemble(state, lua_host)
    }

    /// Creates a runtime with an explicit Lua realm budget.
    ///
    /// # Errors
    ///
    /// A budget that cannot be enforced is rejected.
    pub fn with_lua_limits(provider: Provider, limits: RealmLimits) -> Result<Self, RuntimeError> {
        limits.validate().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        let state = Arc::new(RuntimeState::new(provider, limits.value_limits));
        let lua_host = LuaHost::with_limits(
            Arc::new(RuntimeDispatcher {
                state: Arc::downgrade(&state),
            }),
            limits,
        )
        .map_err(|error| RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string()))?;
        Ok(Self::assemble(state, lua_host))
    }

    fn assemble(state: Arc<RuntimeState>, lua_host: LuaHost) -> Self {
        Self {
            handle: RuntimeHandle {
                inner: Arc::new(RuntimeInner { state, lua_host }),
            },
        }
    }

    /// Returns a lightweight handle for frontends and test drivers.
    pub fn handle(&self) -> RuntimeHandle {
        self.handle.clone()
    }
}

impl Deref for Runtime {
    type Target = RuntimeHandle;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

/// A cloneable runtime handle. It never exposes the kernel, a scope or Lua state.
#[derive(Clone)]
pub struct RuntimeHandle {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    state: Arc<RuntimeState>,
    lua_host: LuaHost,
}

pub(crate) struct RuntimeState {
    pub(crate) kernel: Kernel,
    pub(crate) provider: Provider,
    pub(crate) host: HostExecutor,
    pub(crate) instances: Mutex<BTreeMap<KernelName, Arc<AppInstance>>>,
    runs: Mutex<BTreeMap<KernelName, RunRecord>>,
    next_instance: AtomicU64,
    next_run: AtomicU64,
    pub(crate) value_limits: ValueLimits,
}

struct RunRecord {
    instance: KernelName,
    cancellation: Cancellation,
}

impl RuntimeState {
    fn new(provider: Provider, value_limits: ValueLimits) -> Self {
        Self {
            kernel: Kernel::new(),
            provider,
            host: HostExecutor::start(),
            instances: Mutex::new(BTreeMap::new()),
            runs: Mutex::new(BTreeMap::new()),
            next_instance: AtomicU64::new(1),
            next_run: AtomicU64::new(1),
            value_limits,
        }
    }

    fn allocate_instance(&self) -> AppInstanceId {
        let sequence = self.next_instance.fetch_add(1, Ordering::Relaxed);
        AppInstanceId::from_name(KernelName::from_string(format!(
            "freya.instance.{sequence}"
        )))
    }

    fn allocate_run(&self) -> RunId {
        let sequence = self.next_run.fetch_add(1, Ordering::Relaxed);
        RunId::from_name(KernelName::from_string(format!("freya.run.{sequence}")))
    }

    pub(crate) fn running_instance(
        &self,
        context: &CallContext,
    ) -> Result<Arc<AppInstance>, LuaHostError> {
        let id = context.instance_id().ok_or_else(|| {
            LuaHostError::new(
                freya_lua_host::LuaHostErrorCode::HostUnavailable,
                "a host capability call requires an app instance identity",
            )
        })?;
        let instance = lock(&self.instances).get(id).cloned().ok_or_else(|| {
            LuaHostError::new(
                freya_lua_host::LuaHostErrorCode::RealmClosed,
                "the app instance is not registered",
            )
        })?;
        if instance.is_stopped() {
            return Err(LuaHostError::new(
                freya_lua_host::LuaHostErrorCode::RealmClosed,
                "the app instance has stopped",
            ));
        }
        Ok(instance)
    }
}

/// The state of one running app instance.
pub(crate) struct AppInstance {
    pub(crate) id: AppInstanceId,
    pub(crate) scope: Scope,
    pub(crate) tool_source: Arc<LuaToolSource>,
    pub(crate) app_factory: Arc<LuaPluginFactory>,
    pub(crate) registry: Arc<Registry>,
    mounted: Mutex<Vec<PluginId>>,
    stopped: AtomicBool,
    base_context: CallContext,
}

impl AppInstance {
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }
}

/// The final state of one run.
pub struct RunOutcome {
    run: RunId,
    instance: AppInstanceId,
    value: HostValue,
}

impl RunOutcome {
    /// Returns the run identity.
    pub fn run(&self) -> &RunId {
        &self.run
    }

    /// Returns the app instance identity.
    pub fn instance(&self) -> &AppInstanceId {
        &self.instance
    }

    /// Returns the value the Lua command produced.
    pub fn value(&self) -> &HostValue {
        &self.value
    }
}

/// A run that has been started and can be awaited or cancelled.
pub struct RunHandle {
    id: RunId,
    future: Option<RunFuture>,
    guard: Option<RunGuard>,
}

impl RunHandle {
    /// Returns the run identity.
    pub fn id(&self) -> &RunId {
        &self.id
    }

    /// Cancels the run and wakes its host waits.
    pub fn cancel(&self) {
        if let Some(guard) = &self.guard {
            guard.cancellation.cancel();
        }
    }

    /// Waits for the run result.
    ///
    /// Dropping this future cancels the run and removes it from the active
    /// table. A late Lua result is discarded rather than published.
    pub async fn wait(mut self) -> Result<RunOutcome, RuntimeError> {
        let future = match self.future.take() {
            Some(future) => future,
            None => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::RunNotFound,
                    "the run future was already consumed",
                ));
            }
        };
        let mut guard = match self.guard.take() {
            Some(guard) => guard,
            None => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::RunNotFound,
                    "the run guard was already consumed",
                ));
            }
        };
        let result = future.await;
        guard.disarm();
        result
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        if let Some(guard) = &self.guard {
            guard.cancellation.cancel();
        }
    }
}

struct RunGuard {
    state: Arc<RuntimeState>,
    run: KernelName,
    cancellation: Cancellation,
    armed: bool,
}

impl RunGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancel();
        }
        let _removed = lock(&self.state.runs).remove(&self.run);
    }
}

/// Orders packages so a provider is mounted before a package that requires it.
///
/// A required name that no package in this assembly provides is left for the
/// target scope, so it does not affect the order. A cycle between packages is
/// rejected before any scope or plugin is created; the kernel would otherwise
/// leave the first mount waiting forever.
fn order_packages(
    app: LuaPackage,
    plugins: Vec<LuaPackage>,
) -> Result<Vec<(LuaPackage, bool)>, RuntimeError> {
    let mut remaining = Vec::with_capacity(plugins.len() + 1);
    remaining.push((app, true));
    remaining.extend(plugins.into_iter().map(|package| (package, false)));
    let mut ordered = Vec::with_capacity(remaining.len());
    let mut available = std::collections::BTreeSet::new();
    while !remaining.is_empty() {
        let selected = remaining
            .iter()
            .enumerate()
            .find_map(|(index, (package, _))| {
                let satisfied = package.requires().iter().all(|required| {
                    available.contains(required)
                        || !remaining
                            .iter()
                            .enumerate()
                            .any(|(other_index, (other, _))| {
                                other_index != index && other.provides().contains(required)
                            })
                });
                satisfied.then_some(index)
            });
        let index = selected.ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "the app package assembly contains a required-service cycle",
            )
        })?;
        let (package, is_app) = remaining.remove(index);
        for provided in package.provides() {
            let _inserted = available.insert(provided.clone());
        }
        ordered.push((package, is_app));
    }
    Ok(ordered)
}

/// What one [`RuntimeHandle::stop_app`] removed.
pub struct AppStopReport {
    scope_closed: bool,
    remaining_tools: usize,
}

impl AppStopReport {
    /// Returns whether the app scope is closed.
    pub fn scope_closed(&self) -> bool {
        self.scope_closed
    }

    /// Returns how many tools the refreshed registry still lists.
    pub fn remaining_tools(&self) -> usize {
        self.remaining_tools
    }
}

/// Removes an app instance whose [`RuntimeHandle::start_app`] future was
/// dropped before it finished mounting.
///
/// The guard runs the synchronous part of [`RuntimeHandle::abort_start`]: mark
/// the instance stopped, remove it from the active table, revoke its tools and
/// close its scope. Closing the scope runs the kernel close hook, which removes
/// every plugin record and revokes its effects synchronously, so an abandoned
/// mount leaves no instance, plugin record or open scope behind. Effects whose
/// cleanup needs an await stay in the kernel's pending drains for the next
/// [`Kernel::drain_pending`](freya_kernel::Kernel::drain_pending).
struct StartGuard {
    state: Arc<RuntimeState>,
    instance: Arc<AppInstance>,
    armed: bool,
}

impl StartGuard {
    fn new(state: Arc<RuntimeState>, instance: Arc<AppInstance>) -> Self {
        Self {
            state,
            instance,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.instance.stopped.store(true, Ordering::Release);
        let _removed = lock(&self.state.instances).remove(self.instance.id.as_name());
        self.instance.tool_source.revoke_all();
        self.instance.scope.close();
    }
}

impl RuntimeHandle {
    /// Starts one app and its private plugin packages.
    ///
    /// A package that provides a required service is mounted before the
    /// package that requires it; otherwise the supplied order is kept. A
    /// required-service cycle between the packages is rejected before any
    /// scope is created. A failure unmounts every package started so far and
    /// closes the app scope.
    ///
    /// Dropping this future before it completes removes the half-started
    /// instance synchronously: its plugins are revoked, its scope is closed and
    /// its tools are no longer listed. No caller receives an instance identity
    /// for that abandoned mount.
    pub async fn start_app(
        &self,
        app: LuaPackage,
        plugins: Vec<LuaPackage>,
    ) -> Result<AppInstanceId, RuntimeError> {
        app.validate().map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        let app_id = app.id().clone();
        let ordered = order_packages(app, plugins)?;
        let state = Arc::clone(&self.inner.state);
        let id = state.allocate_instance();
        let scope = state
            .kernel
            .scope()
            .create_child(ScopeVisibility::Inherit)?;
        let tool_source = Arc::new(LuaToolSource::new(format!("{}.tools", app_id.as_str())));
        let mut registry = Registry::new();
        registry.add_source(Arc::clone(&tool_source) as Arc<dyn purr_kit::tool::Source>);
        let registry = Arc::new(registry);
        let base_context = CallContext::new()
            .with_app(app_id)
            .with_instance(id.as_name().clone());
        let app_package = ordered
            .iter()
            .find(|(_, is_app)| *is_app)
            .map(|(package, _)| package.clone())
            .ok_or_else(|| {
                RuntimeError::new(
                    RuntimeErrorCode::InvalidArgument,
                    "the app package assembly has no app package",
                )
            })?;
        let app_factory = Arc::new(
            LuaPluginFactory::new(Arc::new(self.inner.lua_host.clone()), app_package)
                .with_tool_source(Arc::clone(&tool_source))
                .with_context(base_context.clone()),
        );
        let instance = Arc::new(AppInstance {
            id: id.clone(),
            scope,
            tool_source,
            app_factory,
            registry,
            mounted: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
            base_context,
        });
        {
            let mut instances = lock(&state.instances);
            let _previous = instances.insert(instance.id.as_name().clone(), Arc::clone(&instance));
        }
        let mut guard = StartGuard::new(Arc::clone(&state), Arc::clone(&instance));

        for (package, is_app) in ordered {
            let factory: Arc<dyn PluginFactory> = if is_app {
                Arc::clone(&instance.app_factory) as Arc<dyn PluginFactory>
            } else {
                Arc::new(
                    LuaPluginFactory::new(Arc::new(self.inner.lua_host.clone()), package)
                        .with_tool_source(Arc::clone(&instance.tool_source))
                        .with_context(instance.base_context.clone()),
                ) as Arc<dyn PluginFactory>
            };
            match self
                .inner
                .state
                .kernel
                .mount_in(instance.scope.id(), factory)
                .await
            {
                Ok(handle) => lock(&instance.mounted).push(handle.plugin()),
                Err(error) => {
                    self.abort_start(&instance).await;
                    guard.disarm();
                    return Err(error.into());
                }
            }
        }

        let _refresh = instance.registry.refresh().await;
        guard.disarm();
        Ok(id)
    }

    async fn abort_start(&self, instance: &Arc<AppInstance>) {
        instance.stopped.store(true, Ordering::Release);
        let _removed = lock(&self.inner.state.instances).remove(instance.id.as_name());
        let plugins = std::mem::take(&mut *lock(&instance.mounted));
        for plugin in plugins.into_iter().rev() {
            let _unloaded = self
                .inner
                .state
                .kernel
                .unload_in(instance.scope.id(), plugin)
                .await;
        }
        instance.tool_source.revoke_all();
        instance.scope.close();
        let _drained = self.inner.state.kernel.drain_pending().await;
        let _refresh = instance.registry.refresh().await;
    }

    /// Stops an app instance and removes its services, tools and events.
    pub async fn stop_app(&self, id: &AppInstanceId) -> Result<AppStopReport, RuntimeError> {
        let instance = {
            let mut instances = lock(&self.inner.state.instances);
            instances.remove(id.as_name())
        };
        let instance = instance.ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::InstanceNotFound,
                format!("app instance {id} is not running"),
            )
        })?;
        instance.stopped.store(true, Ordering::Release);
        {
            let runs = lock(&self.inner.state.runs);
            for record in runs.values() {
                if record.instance == *instance.id.as_name() {
                    record.cancellation.cancel();
                }
            }
        }
        let plugins = std::mem::take(&mut *lock(&instance.mounted));
        let mut first_error = None;
        for plugin in plugins.into_iter().rev() {
            match self
                .inner
                .state
                .kernel
                .unload_in(instance.scope.id(), plugin)
                .await
            {
                Ok(_report) => {}
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        instance.tool_source.revoke_all();
        instance.scope.close();
        let _drained = self.inner.state.kernel.drain_pending().await;
        let _refresh = instance.registry.refresh().await;
        let report = AppStopReport {
            scope_closed: instance.scope.is_closed(),
            remaining_tools: instance.registry.definitions().len(),
        };
        match first_error {
            Some(error) => Err(error.into()),
            None => Ok(report),
        }
    }

    /// Starts one Lua app command as a cancellable run.
    pub fn start_run(
        &self,
        instance: &AppInstanceId,
        command: impl Into<String>,
        input: HostValue,
    ) -> Result<RunHandle, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", instance.id),
            ));
        }
        let app_runtime = instance.app_factory.package_runtime().ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has no active Lua runtime", instance.id),
            )
        })?;
        let run_id = self.inner.state.allocate_run();
        let cancellation = Cancellation::new();
        {
            let mut runs = lock(&self.inner.state.runs);
            let _previous = runs.insert(
                run_id.as_name().clone(),
                RunRecord {
                    instance: instance.id.as_name().clone(),
                    cancellation: cancellation.clone(),
                },
            );
        }
        let context = instance
            .base_context
            .clone()
            .with_run(run_id.as_name().clone())
            .with_plugin(instance.app_factory.descriptor().id())
            .with_cancellation(cancellation.clone());
        let command = command.into();
        let realm_future = app_runtime.invoke_command(&command, input, &context);
        let state = Arc::clone(&self.inner.state);
        let running = Arc::clone(&instance);
        let run_name = run_id.as_name().clone();
        let output_run = run_id.clone();
        let output_instance = instance.id.clone();
        let run_cancellation = cancellation.clone();
        let future: RunFuture = Box::pin(async move {
            let value = match realm_future.await {
                Ok(_value) if run_cancellation.is_cancelled() => {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::RunCancelled,
                        "the run was cancelled before its result was published",
                    ));
                }
                Ok(value) => value,
                Err(_error) if run_cancellation.is_cancelled() => {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::RunCancelled,
                        "the run was cancelled while its Lua command was running",
                    ));
                }
                Err(error) => return Err(error.into()),
            };
            if running.is_stopped() {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::InstanceStopped,
                    "the app instance stopped before the run result was published",
                ));
            }
            let mut payload = BTreeMap::new();
            let _previous = payload.insert(
                "run".to_owned(),
                HostValue::String(run_name.as_str().to_owned()),
            );
            let _previous = payload.insert(
                "instance".to_owned(),
                HostValue::String(running.id.as_str().to_owned()),
            );
            let _previous = payload.insert("value".to_owned(), value.clone());
            let event = state
                .kernel
                .emit(
                    EventKey::<HostValue>::notify_named("freya.run.completed"),
                    running.scope.id(),
                    Arc::new(HostValue::Map(payload)),
                )
                .await
                .map_err(|error| {
                    RuntimeError::new(RuntimeErrorCode::EventFailed, error.to_string())
                })?;
            if run_cancellation.is_cancelled() {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::RunCancelled,
                    "the run was cancelled while its completion was being published",
                ));
            }
            let _invoked = event.invoked();
            Ok(RunOutcome {
                run: output_run,
                instance: output_instance,
                value,
            })
        });
        Ok(RunHandle {
            id: run_id.clone(),
            future: Some(future),
            guard: Some(RunGuard {
                state: Arc::clone(&self.inner.state),
                run: run_id.as_name().clone(),
                cancellation,
                armed: true,
            }),
        })
    }

    /// Starts and awaits one Lua app command.
    pub async fn run(
        &self,
        instance: &AppInstanceId,
        command: impl Into<String>,
        input: HostValue,
    ) -> Result<RunOutcome, RuntimeError> {
        self.start_run(instance, command, input)?.wait().await
    }

    /// Cancels one active run. Returns whether it was still active.
    pub fn cancel_run(&self, run: &RunId) -> bool {
        match lock(&self.inner.state.runs).get(run.as_name()) {
            Some(record) => {
                record.cancellation.cancel();
                true
            }
            None => false,
        }
    }

    /// Returns whether a run is still active.
    pub fn is_run_active(&self, run: &RunId) -> bool {
        lock(&self.inner.state.runs).contains_key(run.as_name())
    }

    /// Calls a Lua service provided in one app instance's scope.
    pub async fn call_service(
        &self,
        instance: &AppInstanceId,
        service: impl Into<KernelName>,
        arguments: HostValue,
    ) -> Result<HostValue, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", instance.id),
            ));
        }
        let key = ServiceKey::<dyn LuaService>::from_name(service.into());
        let resolved = instance.scope.resolve_leased(key)?;
        let context = instance.base_context.clone();
        Ok(resolved.call(arguments, &context).await?)
    }

    /// Invokes a Lua tool through this instance's purr-kit registry.
    pub async fn invoke_tool(
        &self,
        instance: &AppInstanceId,
        name: &str,
        arguments: HostValue,
    ) -> Result<HostValue, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", instance.id),
            ));
        }
        let name = ToolName::new(name).map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        let json = arguments.to_json();
        if !json.is_object() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "tool arguments must be an object",
            ));
        }
        let text = serde_json::to_string(&json).map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        let arguments = ToolArguments::new(&text).map_err(|error| {
            RuntimeError::new(RuntimeErrorCode::InvalidArgument, error.to_string())
        })?;
        let capabilities = CapSet::new();
        let content = instance
            .registry
            .call(&name, &capabilities.view(), &arguments)
            .await
            .map_err(|error| RuntimeError::new(RuntimeErrorCode::ToolFailed, error.to_string()))?;
        let text = content.as_text();
        match HostValue::from_json_str(&text, &self.inner.state.value_limits) {
            Ok(value) => Ok(value),
            Err(_) => Ok(HostValue::String(text)),
        }
    }

    /// Returns the tool definitions currently listed for one instance.
    pub fn tool_definitions(
        &self,
        instance: &AppInstanceId,
    ) -> Result<Vec<ToolDefinition>, RuntimeError> {
        let instance = self.instance(instance)?;
        Ok(instance.registry.definitions())
    }

    /// Returns the purr-kit source backing one instance's Lua tools.
    pub fn tool_source(&self, instance: &AppInstanceId) -> Option<Arc<LuaToolSource>> {
        lock(&self.inner.state.instances)
            .get(instance.as_name())
            .map(|instance| Arc::clone(&instance.tool_source))
    }

    /// Emits one live kernel event in an app instance scope.
    pub async fn emit(
        &self,
        instance: &AppInstanceId,
        event: impl Into<KernelName>,
        payload: HostValue,
    ) -> Result<usize, RuntimeError> {
        let instance = self.instance(instance)?;
        if instance.is_stopped() {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InstanceStopped,
                format!("app instance {} has stopped", instance.id),
            ));
        }
        let report = self
            .inner
            .state
            .kernel
            .emit(
                EventKey::<HostValue>::notify_named(event),
                instance.scope.id(),
                Arc::new(payload),
            )
            .await
            .map_err(|error| RuntimeError::new(RuntimeErrorCode::EventFailed, error.to_string()))?;
        Ok(report.invoked())
    }

    /// Returns the app runtime of one instance, for command inspection.
    pub fn app_runtime(&self, instance: &AppInstanceId) -> Option<Arc<LuaPackageRuntime>> {
        lock(&self.inner.state.instances)
            .get(instance.as_name())
            .and_then(|instance| instance.app_factory.package_runtime())
    }

    fn instance(&self, id: &AppInstanceId) -> Result<Arc<AppInstance>, RuntimeError> {
        lock(&self.inner.state.instances)
            .get(id.as_name())
            .cloned()
            .ok_or_else(|| {
                RuntimeError::new(
                    RuntimeErrorCode::InstanceNotFound,
                    format!("app instance {id} is not running"),
                )
            })
    }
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
    use freya_plugins::ScriptedGenerator;
    use std::sync::Arc;

    #[test]
    fn providers_are_ordered_before_their_dependents() {
        let app = LuaPackage::new("app", "1.0.0").require("svc");
        let plugin = LuaPackage::new("plugin", "1.0.0").provide("svc");
        let ordered = match order_packages(app, vec![plugin]) {
            Ok(ordered) => ordered,
            Err(error) => panic!("{error}"),
        };
        assert_eq!(ordered.len(), 2);
        assert!(!ordered[0].1, "the provider plugin mounts first");
        assert!(ordered[1].1, "the app mounts second");
    }

    #[test]
    fn a_required_service_cycle_is_rejected_before_mounting() {
        let app = LuaPackage::new("app", "1.0.0")
            .provide("app.svc")
            .require("plugin.svc");
        let plugin = LuaPackage::new("plugin", "1.0.0")
            .provide("plugin.svc")
            .require("app.svc");
        let error = match order_packages(app, vec![plugin]) {
            Ok(_) => panic!("expected a cycle error"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
    }

    #[test]
    fn dropping_the_start_future_mid_mount_removes_the_instance_plugins_and_scope() {
        use std::task::{Context, Poll, Waker};

        let generator = match ScriptedGenerator::with_text("scripted/model", "hi") {
            Ok(generator) => generator,
            Err(error) => panic!("{error}"),
        };
        let runtime = Runtime::new(Provider::new(Arc::new(generator)));
        let state = Arc::clone(&runtime.handle.inner.state);
        let app = LuaPackage::new("lua.dropped", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                r#"freya.app.command("run", function() return { ready = true } end)"#,
                "@lua.dropped/init.lua",
            ),
        );

        let handle = runtime.handle();
        let mut start = Box::pin(handle.start_app(app, Vec::new()));
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        assert!(
            matches!(start.as_mut().poll(&mut context), Poll::Pending),
            "the first poll must only start the mount"
        );
        let scope = {
            let instances = lock(&state.instances);
            let instance = instances
                .values()
                .next()
                .unwrap_or_else(|| panic!("the mount did not register its instance"));
            instance.scope.id()
        };
        assert!(
            !state.kernel.snapshot().plugins().is_empty(),
            "the mount must have started a plugin record before it is dropped"
        );

        drop(start);

        assert!(
            lock(&state.instances).is_empty(),
            "a dropped start future must remove its instance"
        );
        assert!(
            state.kernel.snapshot().plugins().is_empty(),
            "a dropped start future must revoke every mounted plugin"
        );
        assert!(
            state.kernel.scope().find_scope(scope).is_err(),
            "a dropped start future must close the app scope"
        );
    }

    #[test]
    fn dropping_the_runtime_inside_an_async_context_shuts_the_host_executor_down() {
        let generator = match ScriptedGenerator::with_text("scripted/model", "hi") {
            Ok(generator) => generator,
            Err(error) => panic!("{error}"),
        };
        let session = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(session) => session,
            Err(error) => panic!("the test runtime could not start: {error}"),
        };
        session.block_on(async {
            let runtime = Runtime::new(Provider::new(Arc::new(generator)));
            drop(runtime);
        });
    }

    #[test]
    fn dropping_a_runtime_with_a_mounted_app_releases_its_state_and_host_threads() {
        let generator = match ScriptedGenerator::with_text("scripted/model", "hi") {
            Ok(generator) => generator,
            Err(error) => panic!("{error}"),
        };
        let runtime = Runtime::new(Provider::new(Arc::new(generator)));
        let state_weak = Arc::downgrade(&runtime.handle.inner.state);
        let executor_finished = runtime.handle.inner.state.host.finished();
        let session = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(session) => session,
            Err(error) => panic!("the test runtime could not start: {error}"),
        };
        let app = LuaPackage::new("lua.dropped-runtime", "1.0.0").with_source(
            freya_lua_host::PackageSource::inline(
                r#"freya.app.command("run", function() return { ready = true } end)"#,
                "@lua.dropped-runtime/init.lua",
            ),
        );
        let instance = match session.block_on(runtime.start_app(app, Vec::new())) {
            Ok(instance) => instance,
            Err(error) => panic!("the app did not start: {error}"),
        };
        let realm = match runtime.app_runtime(&instance) {
            Some(realm) => realm,
            None => panic!("the started app has no Lua realm"),
        };
        let realm_weak = Arc::downgrade(&realm);
        drop(realm);

        drop(runtime);
        drop(session);

        assert!(
            state_weak.upgrade().is_none(),
            "dropping the runtime must release the state even while an app is mounted"
        );
        assert!(
            realm_weak.upgrade().is_none(),
            "dropping the state must drop the app realm handle"
        );
        assert!(
            executor_finished.load(std::sync::atomic::Ordering::Acquire),
            "dropping the state must join the Tokio host executor thread"
        );
    }

    #[test]
    fn identities_are_unique_and_readable() {
        let state = RuntimeState::new(
            Provider::new(Arc::new(
                match ScriptedGenerator::with_text("scripted/model", "hi") {
                    Ok(generator) => generator,
                    Err(error) => panic!("{error}"),
                },
            )),
            ValueLimits::default(),
        );
        let first = state.allocate_instance();
        let second = state.allocate_instance();
        assert_ne!(first, second);
        assert!(first.as_str().starts_with("freya.instance."));
    }
}
