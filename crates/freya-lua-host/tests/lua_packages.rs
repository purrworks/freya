//! End-to-end Lua package tests: services, events and purr-kit tools.

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use freya_kernel::{
    EventKey, Kernel, KernelError, Plugin, PluginContext, PluginDescriptor, PluginFactory,
    PluginFuture, PluginId, PluginVersion, ScopeVisibility, ServiceKey,
};
use freya_lua_host::{
    CallContext, HostValue, LuaHost, LuaPackage, LuaPackageRuntime, LuaPluginFactory, LuaService,
    LuaToolSource,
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
