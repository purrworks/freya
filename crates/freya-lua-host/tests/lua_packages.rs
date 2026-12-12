//! End-to-end Lua package tests: services, events and purr-kit tools.

mod common;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use freya_kernel::{
    EventKey, Kernel, KernelError, Plugin, PluginContext, PluginDescriptor, PluginFactory,
    PluginFuture, PluginId, PluginVersion, ScopeVisibility, ServiceKey,
};
use freya_lua_host::{
    CallContext, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue, LuaHost, LuaHostError,
    LuaHostErrorCode, LuaPackage, LuaPackageRuntime, LuaPluginFactory, LuaService, LuaToolSource,
    PackageSource,
};
use purr_kit::message::{ToolArguments, ToolName};
use purr_kit::tool::{CapSet, Registry};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

struct ConsumerPlugin {
    descriptor: PluginDescriptor,
}

impl Plugin for ConsumerPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        Box::pin(async move {
            let service = context
                .resolve(ServiceKey::<dyn LuaService>::from_name("svc"))
                .map_err(|_| KernelError::InternalState {
                    detail: "the consumer could not resolve the Lua service",
                })?;
            let mut arguments = BTreeMap::new();
            let _previous = arguments.insert("value".to_owned(), HostValue::Integer(3));
            let value = service
                .call(HostValue::Map(arguments), &CallContext::new())
                .await
                .map_err(|_| KernelError::InternalState {
                    detail: "the Lua service call failed",
                })?;
            let doubled = value
                .get("doubled")
                .and_then(HostValue::as_i64)
                .unwrap_or(-1);
            let _registered = context
                .register(ServiceKey::<i64>::from_name("result"), Arc::new(doubled))
                .map_err(|_| KernelError::InternalState {
                    detail: "the consumer could not register its result",
                })?;
            Ok(())
        })
    }
}

struct ConsumerFactory {
    descriptor: PluginDescriptor,
}

impl PluginFactory for ConsumerFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(ConsumerPlugin {
            descriptor: self.descriptor.clone(),
        }))
    }
}

struct EmitterPlugin {
    descriptor: PluginDescriptor,
    captured: Arc<Mutex<Option<PluginContext>>>,
}

impl Plugin for EmitterPlugin {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn load<'a>(&'a mut self, context: PluginContext) -> PluginFuture<'a> {
        *lock(&self.captured) = Some(context);
        Box::pin(async { Ok(()) })
    }
}

struct EmitterFactory {
    descriptor: PluginDescriptor,
    captured: Arc<Mutex<Option<PluginContext>>>,
}

impl PluginFactory for EmitterFactory {
    fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    fn create(&self) -> Result<Box<dyn Plugin>, KernelError> {
        Ok(Box::new(EmitterPlugin {
            descriptor: self.descriptor.clone(),
            captured: Arc::clone(&self.captured),
        }))
    }
}

fn host() -> LuaHost {
    LuaHost::new(test_dispatcher())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[test]
fn a_lua_service_is_resolved_and_called_by_a_dependent_plugin() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let package = LuaPackage::new(String::from("lua.provider"), String::from("1.0.0"))
        .provide("svc")
        .with_source(freya_lua_host::PackageSource::inline(
            r#"
            freya.context.register_service("svc", function(args)
                local value = args.value or 0
                return { value = value, doubled = value * 2 }
            end)
            "#,
            "@lua.provider/init.lua",
        ));
    let provider = Arc::new(LuaPluginFactory::new(Arc::new(host()), package));
    let provider_handle = expect_ok(block_on(
        kernel.mount_in(scope.id(), provider as Arc<dyn PluginFactory>),
    ));
    assert_eq!(provider_handle.plugin().as_str(), "lua.provider");

    let descriptor =
        PluginDescriptor::new(PluginId::new("test.consumer"), PluginVersion::new("1.0.0"))
            .provide(ServiceKey::<i64>::from_name("result"))
            .require(ServiceKey::<dyn LuaService>::from_name("svc"));
    let consumer = Arc::new(ConsumerFactory { descriptor });
    let _consumer_handle = expect_ok(block_on(kernel.mount_in(scope.id(), consumer)));

    let result = expect_ok(scope.resolve(ServiceKey::<i64>::from_name("result")));
    assert_eq!(*result, 6);
}

#[test]
fn a_lua_notify_handler_receives_the_payload_and_event_identity() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let package = LuaPackage::new("lua.events", "1.0.0")
        .provide("last")
        .with_source(freya_lua_host::PackageSource::inline(
            r#"
            local last = nil
            freya.events.on("app.ping", function(event)
                last = {
                    payload = event.payload,
                    scope = event.scope,
                    owner = event.owner,
                    generation = event.generation,
                    sequence = event.sequence
                }
            end)
            freya.context.register_service("last", function()
                return last
            end)
            "#,
            "@lua.events/init.lua",
        ));
    let factory = Arc::new(LuaPluginFactory::new(Arc::new(host()), package));
    let mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));

    let captured = Arc::new(Mutex::new(None));
    let emitter = Arc::new(EmitterFactory {
        descriptor: PluginDescriptor::new(
            PluginId::new("test.emitter"),
            PluginVersion::new("1.0.0"),
        ),
        captured: Arc::clone(&captured),
    });
    let _emitter = expect_ok(block_on(kernel.mount_in(scope.id(), emitter)));
    let emitter_context = match lock(&captured).take() {
        Some(context) => context,
        None => panic!("the emitter plugin did not capture its context"),
    };
    let emitter_scope = emitter_context.scope_id();
    let report = expect_ok(block_on(emitter_context.emit(
        EventKey::<HostValue>::notify_named("app.ping"),
        Arc::new(HostValue::String("hello".to_owned())),
    )));
    assert_eq!(report.invoked(), 1);
    assert_eq!(report.scope_id(), emitter_scope);

    let service = expect_ok(scope.resolve(ServiceKey::<dyn LuaService>::from_name("last")));
    let value = expect_ok(block_on(service.call(HostValue::Null, &CallContext::new())));
    assert_eq!(
        value.get("payload"),
        Some(&HostValue::String("hello".to_owned()))
    );
    assert_eq!(
        value.get("scope"),
        Some(&HostValue::String(emitter_scope.to_string()))
    );
    assert!(value.get("owner").is_some());
    assert!(value.get("generation").is_some());

    let _unloaded = expect_ok(block_on(kernel.unload_in(scope.id(), mounted.plugin())));
    let after_unload = expect_ok(block_on(emitter_context.emit(
        EventKey::<HostValue>::notify_named("app.ping"),
        Arc::new(HostValue::String("after".to_owned())),
    )));
    assert_eq!(after_unload.invoked(), 0);
}

#[test]
fn a_lua_tool_is_listed_executed_and_removed_with_its_source() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let source = Arc::new(LuaToolSource::new("lua.tools"));
    let mut registry = Registry::new();
    registry.add_source(Arc::clone(&source) as Arc<dyn purr_kit::tool::Source>);

    let package =
        LuaPackage::new("lua.tools", "1.0.0").with_source(freya_lua_host::PackageSource::inline(
            r#"
            freya.tools.register({
                name = "echo",
                description = "Echo one text field",
                input_schema = { type = "object", properties = { text = { type = "string" } } }
            }, function(args)
                return { echoed = args.text, from = "lua" }
            end)
            "#,
            "@lua.tools/init.lua",
        ));
    let factory = Arc::new(
        LuaPluginFactory::new(Arc::new(host()), package).with_tool_source(Arc::clone(&source)),
    );

    let before = block_on(registry.refresh());
    assert!(before.is_empty());
    assert!(registry.definitions().is_empty());

    let mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), factory as Arc<dyn PluginFactory>),
    ));
    let after = block_on(registry.refresh());
    assert_eq!(after.added.len(), 1);
    let definitions = registry.definitions();
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].name.as_str(), "echo");

    let name = expect_ok(ToolName::new("echo"));
    let arguments = expect_ok(ToolArguments::new(r#"{"text":"hello"}"#));
    let capabilities = CapSet::new();
    let content = expect_ok(block_on(registry.call(
        &name,
        &capabilities.view(),
        &arguments,
    )));
    assert!(content.as_text().contains("hello"));

    let _unloaded = expect_ok(block_on(kernel.unload_in(scope.id(), mounted.plugin())));
    let removed = block_on(registry.refresh());
    assert_eq!(removed.removed.len(), 1);
    assert!(registry.definitions().is_empty());
    let late = expect_err(block_on(registry.call(
        &name,
        &capabilities.view(),
        &arguments,
    )));
    assert!(!late.to_string().is_empty());
}

#[test]
fn unloading_revokes_the_service_and_the_realm_rejects_new_calls() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let package = LuaPackage::new("lua.revoke", "1.0.0")
        .provide("svc")
        .with_source(freya_lua_host::PackageSource::inline(
            r#"
            freya.context.register_service("svc", function()
                return { alive = true }
            end)
            "#,
            "@lua.revoke/init.lua",
        ));
    let factory = Arc::new(LuaPluginFactory::new(Arc::new(host()), package));
    let mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), Arc::clone(&factory) as Arc<dyn PluginFactory>),
    ));
    let runtime: Arc<LuaPackageRuntime> = match factory.package_runtime() {
        Some(runtime) => runtime,
        None => panic!("the factory did not expose its runtime"),
    };
    let handle = expect_ok(scope.resolve(ServiceKey::<dyn LuaService>::from_name("svc")));
    let service = handle.into_value();

    let _unloaded = expect_ok(block_on(kernel.unload_in(scope.id(), mounted.plugin())));
    let error = expect_err(scope.resolve(ServiceKey::<dyn LuaService>::from_name("svc")));
    assert!(!error.to_string().is_empty());
    assert!(!runtime.is_active());
    let late = expect_err(block_on(service.call(HostValue::Null, &CallContext::new())));
    assert!(!late.message().is_empty());
}

#[test]
fn two_sibling_scopes_keep_the_same_dynamic_name_isolated() {
    let kernel = Kernel::new();
    let left = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let right = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));

    let left_package = LuaPackage::new("lua.same", "1.0.0")
        .provide("svc")
        .with_source(freya_lua_host::PackageSource::inline(
            r#"freya.context.register_service("svc", function() return { side = "left" } end)"#,
            "@lua.same/left.lua",
        ));
    let right_package = LuaPackage::new("lua.same", "1.0.0")
        .provide("svc")
        .with_source(freya_lua_host::PackageSource::inline(
            r#"freya.context.register_service("svc", function() return { side = "right" } end)"#,
            "@lua.same/right.lua",
        ));
    let left_factory = Arc::new(LuaPluginFactory::new(Arc::new(host()), left_package));
    let right_factory = Arc::new(LuaPluginFactory::new(Arc::new(host()), right_package));
    let _left_mounted = expect_ok(block_on(
        kernel.mount_in(left.id(), left_factory as Arc<dyn PluginFactory>),
    ));
    let _right_mounted = expect_ok(block_on(
        kernel.mount_in(right.id(), right_factory as Arc<dyn PluginFactory>),
    ));

    let left_service = expect_ok(left.resolve(ServiceKey::<dyn LuaService>::from_name("svc")));
    let right_service = expect_ok(right.resolve(ServiceKey::<dyn LuaService>::from_name("svc")));
    let left_value = expect_ok(block_on(
        left_service.call(HostValue::Null, &CallContext::new()),
    ));
    let right_value = expect_ok(block_on(
        right_service.call(HostValue::Null, &CallContext::new()),
    ));
    assert_eq!(
        left_value.get("side"),
        Some(&HostValue::String("left".to_owned()))
    );
    assert_eq!(
        right_value.get("side"),
        Some(&HostValue::String("right".to_owned()))
    );
}

#[test]
fn a_host_value_map_is_a_real_lua_table_argument() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let package = LuaPackage::new("lua.args", "1.0.0")
        .provide("echo")
        .with_source(freya_lua_host::PackageSource::inline(
            r#"
            freya.context.register_service("echo", function(args)
                return { text = args.text, count = args.count }
            end)
            "#,
            "@lua.args/init.lua",
        ));
    let factory = Arc::new(LuaPluginFactory::new(Arc::new(host()), package));
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), factory as Arc<dyn PluginFactory>),
    ));
    let service = expect_ok(scope.resolve(ServiceKey::<dyn LuaService>::from_name("echo")));
    let mut args = BTreeMap::new();
    let _previous = args.insert("text".to_owned(), HostValue::String("hello".to_owned()));
    let _previous = args.insert("count".to_owned(), HostValue::Integer(2));
    let value = expect_ok(block_on(
        service.call(HostValue::Map(args), &CallContext::new()),
    ));
    assert_eq!(
        value.get("text"),
        Some(&HostValue::String("hello".to_owned()))
    );
    assert_eq!(value.get("count").and_then(HostValue::as_i64), Some(2));
}

/// A dispatcher whose model call signals that it was reached and then holds the
/// realm until the test opens the gate.
struct GatedDispatcher {
    entered: Mutex<Option<mpsc::Sender<()>>>,
    open: Arc<(Mutex<bool>, Condvar)>,
}

impl HostDispatcher for GatedDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        if let Some(sender) = lock(&self.entered).take() {
            let _sent = sender.send(());
        }
        let mut open = lock(&self.open.0);
        while !*open {
            open = match self.open.1.wait(open) {
                Ok(open) => open,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        Ok(HostLlmResponse {
            text: "held".to_owned(),
            model: "scripted/model".to_owned(),
            finish: "stop".to_owned(),
            tool_calls: Vec::new(),
        })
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

/// Polls a reload future until `committed` observes the new generation.
///
/// The thread parks on the realm's waker between polls; there is no sleep or
/// spin. The future is expected to stay pending at the old activation's drain
/// wait; a test that lets it complete early fails on its own assertions.
struct ParkWaker(std::thread::Thread);

impl std::task::Wake for ParkWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn poll_until_committed<F: Future>(future: &mut Pin<Box<F>>, committed: &dyn Fn() -> bool) {
    loop {
        let waker = Waker::from(Arc::new(ParkWaker(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        match future.as_mut().poll(&mut context) {
            Poll::Pending => {}
            Poll::Ready(_) => return,
        }
        if committed() {
            return;
        }
        std::thread::park();
    }
}

fn tool_call(registry: &Registry, name: &str) -> String {
    let name = expect_ok(ToolName::new(name));
    let arguments = expect_ok(ToolArguments::new("{}"));
    let capabilities = CapSet::new();
    let content = expect_ok(block_on(registry.call(
        &name,
        &capabilities.view(),
        &arguments,
    )));
    content.as_text()
}

#[test]
fn a_staged_lua_tool_stays_invisible_until_its_activation_commits() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let source = Arc::new(LuaToolSource::new("lua.staged.tools"));
    let mut registry = Registry::new();
    registry.add_source(Arc::clone(&source) as Arc<dyn purr_kit::tool::Source>);

    let (entered, wait) = mpsc::channel();
    let open = Arc::new((Mutex::new(false), Condvar::new()));
    let host = LuaHost::new(Arc::new(GatedDispatcher {
        entered: Mutex::new(Some(entered)),
        open: Arc::clone(&open),
    }));
    let package = LuaPackage::new("lua.staged", "1.0.0").with_source(PackageSource::inline(
        r#"
        freya.tools.register({
            name = "staged",
            description = "Registered before the load finishes",
            input_schema = { type = "object" }
        }, function()
            return { ok = true }
        end)
        freya.llm.generate({ prompt = "hold the load open" })
        "#,
        "@lua.staged/init.lua",
    ));
    let factory = Arc::new(
        LuaPluginFactory::new(Arc::new(host), package).with_tool_source(Arc::clone(&source)),
    );

    let mut mount = Box::pin(kernel.mount_in(scope.id(), factory as Arc<dyn PluginFactory>));
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    assert!(
        matches!(mount.as_mut().poll(&mut context), Poll::Pending),
        "the load must still be running"
    );
    match wait.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the package entry never reached the model call: {error}"),
    }

    let before = block_on(registry.refresh());
    assert!(
        before.added.is_empty(),
        "a loading activation must not add a tool definition"
    );
    assert!(
        registry.definitions().is_empty(),
        "a loading activation must not expose its tools"
    );
    assert!(source.definitions().is_empty());

    {
        let mut state = lock(&open.0);
        *state = true;
        open.1.notify_all();
    }
    let _mounted = expect_ok(block_on(mount));

    let after = block_on(registry.refresh());
    assert_eq!(after.added.len(), 1);
    assert_eq!(after.added[0].as_str(), "staged");
    assert_eq!(registry.definitions().len(), 1);
}

fn reload_package(version: &'static str, generation: &'static str) -> LuaPackage {
    LuaPackage::new("lua.reload.tools", version)
        .provide("lua.reload.held")
        .with_source(PackageSource::inline(
            format!(
                r#"
                freya.context.register_service("lua.reload.held", function()
                    return {{ held = true }}
                end)
                freya.tools.register({{
                    name = "echo",
                    description = "Echo the activation",
                    input_schema = {{ type = "object" }}
                }}, function()
                    return {{ generation = "{generation}" }}
                end)
                "#
            ),
            "@lua.reload.tools/init.lua",
        ))
}

#[test]
fn a_reload_lists_only_the_newest_definition_for_one_tool_name() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let source = Arc::new(LuaToolSource::new("lua.reload.tools"));
    let mut registry = Registry::new();
    registry.add_source(Arc::clone(&source) as Arc<dyn purr_kit::tool::Source>);

    let first = Arc::new(
        LuaPluginFactory::new(Arc::new(host()), reload_package("1.0.0", "one"))
            .with_tool_source(Arc::clone(&source)),
    );
    let mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), first as Arc<dyn PluginFactory>),
    ));
    let old_generation = mounted.generation();
    let _ = block_on(registry.refresh());
    assert_eq!(registry.definitions().len(), 1);
    assert!(tool_call(&registry, "echo").contains("one"));

    let lease =
        expect_ok(scope.resolve_leased(ServiceKey::<dyn LuaService>::from_name("lua.reload.held")));
    let second = Arc::new(
        LuaPluginFactory::new(Arc::new(host()), reload_package("2.0.0", "two"))
            .with_tool_source(Arc::clone(&source)),
    );
    let id = PluginId::new("lua.reload.tools");
    let mut reload = Box::pin(kernel.reload_in(scope.id(), second as Arc<dyn PluginFactory>));
    poll_until_committed(&mut reload, &|| {
        kernel
            .plugin_handle_in(scope.id(), &id)
            .map(|handle| handle.generation() != old_generation)
            .unwrap_or(false)
    });

    let _ = block_on(registry.refresh());
    assert_eq!(
        registry.definitions().len(),
        1,
        "a reload must not list the old and the new definition together"
    );
    assert!(
        tool_call(&registry, "echo").contains("two"),
        "the committed generation must answer during the old drain"
    );

    drop(lease);
    let _outcome = expect_ok(block_on(reload));
    let _ = block_on(registry.refresh());
    assert_eq!(registry.definitions().len(), 1);
    assert!(tool_call(&registry, "echo").contains("two"));
}

#[test]
fn a_failed_reload_keeps_the_previous_tool_definition() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let source = Arc::new(LuaToolSource::new("lua.failed.tools"));
    let mut registry = Registry::new();
    registry.add_source(Arc::clone(&source) as Arc<dyn purr_kit::tool::Source>);

    let first = Arc::new(
        LuaPluginFactory::new(Arc::new(host()), reload_package("1.0.0", "one"))
            .with_tool_source(Arc::clone(&source)),
    );
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), first as Arc<dyn PluginFactory>),
    ));
    let _ = block_on(registry.refresh());
    let before = tool_call(&registry, "echo");
    assert!(before.contains("one"));

    let failing = LuaPackage::new("lua.reload.tools", "2.0.0").with_source(PackageSource::inline(
        r#"
            freya.tools.register({
                name = "echo",
                description = "A definition the failed activation tries to publish",
                input_schema = { type = "object" }
            }, function()
                return { generation = "two" }
            end)
            error("the new activation fails")
            "#,
        "@lua.reload.tools/init.lua",
    ));
    let factory = Arc::new(
        LuaPluginFactory::new(Arc::new(host()), failing).with_tool_source(Arc::clone(&source)),
    );
    let error = expect_err(block_on(
        kernel.reload_in(scope.id(), factory as Arc<dyn PluginFactory>),
    ));
    assert!(!error.to_string().is_empty());

    let _ = block_on(registry.refresh());
    assert_eq!(registry.definitions().len(), 1);
    let after = tool_call(&registry, "echo");
    assert!(
        after.contains("one"),
        "a failed activation must not replace the old tool: {after}"
    );
}

#[test]
fn a_lua_callback_cannot_register_services_events_or_tools() {
    let kernel = Kernel::new();
    let scope = expect_ok(kernel.scope().create_child(ScopeVisibility::Inherit));
    let source = Arc::new(LuaToolSource::new("lua.closed.tools"));
    let mut registry = Registry::new();
    registry.add_source(Arc::clone(&source) as Arc<dyn purr_kit::tool::Source>);

    let package = LuaPackage::new("lua.closed", "1.0.0")
        .provide("lua.closed.service")
        .with_source(PackageSource::inline(
            r#"
            freya.context.register_service("lua.closed.service", function()
                freya.context.register_service("lua.closed.late", function()
                    return { late = true }
                end)
            end)
            freya.events.on("app.ping", function()
                freya.events.on("app.late", function() end)
            end)
            freya.tools.register({
                name = "late",
                description = "A tool that tries to register another tool",
                input_schema = { type = "object" }
            }, function()
                freya.tools.register({
                    name = "later",
                    description = "Registered from a callback",
                    input_schema = { type = "object" }
                }, function() end)
            end)
            "#,
            "@lua.closed/init.lua",
        ));
    let factory = Arc::new(
        LuaPluginFactory::new(Arc::new(host()), package).with_tool_source(Arc::clone(&source)),
    );
    let _mounted = expect_ok(block_on(
        kernel.mount_in(scope.id(), factory as Arc<dyn PluginFactory>),
    ));
    let _ = block_on(registry.refresh());

    let service = expect_ok(scope.resolve(ServiceKey::<dyn LuaService>::from_name(
        "lua.closed.service",
    )));
    let error = expect_err(block_on(service.call(HostValue::Null, &CallContext::new())));
    assert_eq!(error.code(), LuaHostErrorCode::RegistrationClosed);

    let tool_error = expect_err(block_on(async {
        let name = expect_ok(ToolName::new("late"));
        let arguments = expect_ok(ToolArguments::new("{}"));
        let capabilities = CapSet::new();
        registry.call(&name, &capabilities.view(), &arguments).await
    }));
    assert!(
        tool_error.to_string().contains("REGISTRATION_CLOSED"),
        "a tool callback must not register tools: {tool_error}"
    );

    let report = expect_ok(block_on(kernel.emit(
        EventKey::<HostValue>::notify_named("app.ping"),
        scope.id(),
        Arc::new(HostValue::Null),
    )));
    let failures = report.failures();
    assert_eq!(
        failures.len(),
        1,
        "the event callback must fail with REGISTRATION_CLOSED"
    );
    match &failures[0] {
        KernelError::AdapterFailed { code, .. } => assert_eq!(*code, "REGISTRATION_CLOSED"),
        other => panic!("expected an adapter failure, got {other}"),
    }
}
