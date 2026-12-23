//! Integration tests for the `freya.prompt`, `freya.hooks` and scoped
//! `freya.events` SDK primitives.

mod common;

use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, HostContinuation, HostDispatcher, HostEventEmission, HostLlmRequest,
    HostLlmResponse, HostValue, LuaBackendHookMode, LuaEventMode, LuaEventScope, LuaHost,
    LuaHostError, LuaHostErrorCode, LuaRegistrations, PackageSource, RealmHandle,
    MAX_REGISTRATIONS_PER_LOAD,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

fn load_entry(realm: &RealmHandle, source: &str) -> Result<LuaRegistrations, LuaHostError> {
    block_on(realm.load(
        &PackageSource::inline(source, "@test/extensions/entry.lua"),
        CallContext::new(),
    ))
}

#[test]
fn loading_an_entry_stages_prompt_sections_and_hooks_in_order() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.prompt.register({ id = "chat.style", priority = 20 }, function(context)
            return "style"
        end)
        freya.prompt.register({ id = "chat.rules" }, function(context)
            return "rules"
        end)
        freya.hooks.register({ name = "before_turn", mode = "transform", priority = -5 }, function(event)
            return event.payload
        end)
        freya.hooks.register({ name = "after_turn" }, function(event)
            return nil
        end)
        "#,
    ));

    assert_eq!(registrations.prompt_sections.len(), 2);
    assert_eq!(registrations.prompt_sections[0].id, "chat.style");
    assert_eq!(registrations.prompt_sections[0].priority, 20);
    assert_eq!(registrations.prompt_sections[1].id, "chat.rules");
    assert_eq!(registrations.prompt_sections[1].priority, 0);
    assert_ne!(
        registrations.prompt_sections[0].callback,
        registrations.prompt_sections[1].callback
    );

    assert_eq!(registrations.hooks.len(), 2);
    assert_eq!(registrations.hooks[0].name, "before_turn");
    assert_eq!(registrations.hooks[0].mode, LuaBackendHookMode::Transform);
    assert_eq!(registrations.hooks[0].priority, -5);
    assert_eq!(registrations.hooks[1].name, "after_turn");
    assert_eq!(registrations.hooks[1].mode, LuaBackendHookMode::Observe);
    assert_eq!(registrations.hooks[1].priority, 0);

    let callback = registrations.prompt_sections[0].callback;
    let value = expect_ok(block_on(realm.call_callback(
        callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(value, HostValue::String("style".to_owned()));
    realm.shutdown();
}

#[test]
fn prompt_and_hook_registrations_are_closed_after_the_entry_chunk() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new();
    expect_ok(block_on(realm.load(
        &PackageSource::inline("return true", "@test/extensions/init.lua"),
        context.clone(),
    )));

    for expression in [
        r#"freya.prompt.register({ id = "late.section" }, function() return "x" end)"#,
        r#"freya.hooks.register({ name = "late.hook" }, function() end)"#,
    ] {
        let error = expect_err(block_on(realm.eval(
            expression,
            "@test/extensions/late",
            context.clone(),
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::RegistrationClosed,
            "expression: {expression}"
        );
    }
    realm.shutdown();
}

#[test]
fn invalid_prompt_and_hook_registrations_fail_closed() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let oversized = "a".repeat(129);
    let cases = [
        (
            r#"freya.prompt.register({}, function() return "x" end)"#.to_owned(),
            "requires an id",
        ),
        (
            r#"freya.prompt.register({ id = 7 }, function() return "x" end)"#.to_owned(),
            "id",
        ),
        (
            format!(
                r#"freya.prompt.register({{ id = "{oversized}" }}, function() return "x" end)"#
            ),
            "prompt section id",
        ),
        (
            r#"freya.prompt.register({ id = "ok", extra = true }, function() end)"#.to_owned(),
            "unknown prompt section field",
        ),
        (
            r#"freya.prompt.register({ id = "ok", priority = 1.5 }, function() end)"#.to_owned(),
            "priority",
        ),
        (
            r#"freya.prompt.register({ id = "ok", priority = 1000001 }, function() end)"#
                .to_owned(),
            "priority",
        ),
        (
            r#"freya.prompt.register({ id = "ok", priority = -1000001 }, function() end)"#
                .to_owned(),
            "priority",
        ),
        (
            r#"freya.prompt.register({ id = "ok" }, "not a function")"#.to_owned(),
            "callback",
        ),
        (
            r#"freya.prompt.register({ id = "dup" }, function() end)
            freya.prompt.register({ id = "dup" }, function() end)"#
                .to_owned(),
            "already registered",
        ),
        (
            r#"freya.hooks.register({}, function() end)"#.to_owned(),
            "requires a name",
        ),
        (
            r#"freya.hooks.register({ name = "" }, function() end)"#.to_owned(),
            "backend hook name",
        ),
        (
            r#"freya.hooks.register({ name = "h", mode = "notify" }, function() end)"#.to_owned(),
            "mode",
        ),
        (
            r#"freya.hooks.register({ name = "h", extra = 1 }, function() end)"#.to_owned(),
            "unknown backend hook field",
        ),
        (
            r#"freya.hooks.register({ name = "h", priority = 1000001 }, function() end)"#
                .to_owned(),
            "priority",
        ),
        (
            r#"freya.hooks.register({ name = "h" }, function() end)
            freya.hooks.register({ name = "h" }, function() end)"#
                .to_owned(),
            "already registered",
        ),
    ];
    for (source, fragment) in cases {
        let error = expect_err(load_entry(&realm, &source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::RegistrationInvalid,
            "source: {source}"
        );
        assert!(
            error.message().contains(fragment),
            "message `{}` did not contain `{fragment}` for source: {source}",
            error.message()
        );
    }

    // A failed load drops staged batches and the next load starts clean.
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.prompt.register({ id = "clean" }, function() return "ok" end)
        freya.hooks.register({ name = "clean", mode = "observe" }, function() end)
        freya.hooks.register({ name = "clean", mode = "intercept" }, function() end)
        "#,
    ));
    assert_eq!(registrations.prompt_sections.len(), 1);
    assert_eq!(registrations.hooks.len(), 2);
    realm.shutdown();
}

#[test]
fn freya_events_on_preserves_notify_instance_defaults_and_subscribe_is_closed() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.events.on("chat.event", function() return 2 end)
        freya.events.subscribe("chat.transform", { mode = "transform" }, function(event)
            return event.payload
        end)
        freya.events.subscribe("chat.local", { scope = "local", mode = "intercept" }, function(event)
            return { stop = true }
        end)
        "#,
    ));
    assert_eq!(registrations.events.len(), 3);
    assert_eq!(registrations.events[0].name, "chat.event");
    assert_eq!(registrations.events[0].mode, LuaEventMode::Notify);
    assert_eq!(registrations.events[0].scope, LuaEventScope::Instance);
    assert_eq!(registrations.events[1].name, "chat.transform");
    assert_eq!(registrations.events[1].mode, LuaEventMode::Transform);
    assert_eq!(registrations.events[1].scope, LuaEventScope::Instance);
    assert_eq!(registrations.events[2].name, "chat.local");
    assert_eq!(registrations.events[2].mode, LuaEventMode::Intercept);
    assert_eq!(registrations.events[2].scope, LuaEventScope::Local);

    for source in [
        r#"freya.events.on("", function() end)"#,
        r#"freya.events.subscribe("", {}, function() end)"#,
        r#"freya.events.subscribe("x", nil, function() end)"#,
        r#"freya.events.subscribe("x", { mode = "observe" }, function() end)"#,
        r#"freya.events.subscribe("x", { scope = "run" }, function() end)"#,
        r#"freya.events.subscribe("x", { scope = "host" }, function() end)"#,
        r#"freya.events.subscribe("x", { extra = true }, function() end)"#,
        r#"freya.events.subscribe("x", { mode = 7 }, function() end)"#,
        r#"freya.events.subscribe("x", {}, "not a function")"#,
    ] {
        let error = expect_err(load_entry(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::RegistrationInvalid,
            "source: {source}"
        );
    }
    realm.shutdown();
}

#[test]
fn scoped_event_emission_requires_a_task_and_uses_the_host_seam() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new()
        .with_app("events.app")
        .with_instance("events.instance")
        .with_plugin("events.plugin");
    expect_ok(block_on(realm.load(
        &PackageSource::inline("return true", "@test/events/init.lua"),
        context.clone(),
    )));

    let error = expect_err(block_on(realm.eval(
        r#"freya.events.emit("chat.ping", { n = 1 })"#,
        "@test/events/outside-task",
        context.clone(),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::AsyncState);

    let value = expect_ok(block_on(realm.eval(
        r#"
        outcome = nil
        freya.async.spawn(function()
            local ok, failure = pcall(function()
                freya.events.emit("chat.ping", { n = 1 })
            end)
            outcome = { ok = ok, failure = tostring(failure) }
        end)
        return true
        "#,
        "@test/events/unavailable",
        context.clone(),
    )));
    assert_eq!(value, HostValue::Bool(true));
    let outcome = expect_ok(block_on(realm.eval(
        "return outcome",
        "@test/events/unavailable-outcome",
        context,
    )));
    assert_eq!(outcome.get("ok"), Some(&HostValue::Bool(false)));
    let failure = outcome
        .get("failure")
        .and_then(HostValue::as_str)
        .unwrap_or_default();
    assert!(
        failure.contains("HOST_UNAVAILABLE"),
        "the default dispatcher must report emission unavailable, got `{failure}`"
    );
    realm.shutdown();
}

struct RecordingEmitDispatcher {
    emissions: Mutex<Vec<RecordedEmission>>,
}

struct RecordedEmission {
    emission: HostEventEmission,
    continuation: HostContinuation,
    context: CallContext,
}

impl RecordingEmitDispatcher {
    fn new() -> Self {
        Self {
            emissions: Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> RecordedEmission {
        let mut emissions = lock(&self.emissions);
        if emissions.is_empty() {
            panic!("no scoped event emission was recorded");
        }
        emissions.remove(0)
    }

    fn len(&self) -> usize {
        lock(&self.emissions).len()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl HostDispatcher for RecordingEmitDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the recording dispatcher has no model provider",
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
            "the recording dispatcher has no tool registry",
        ))
    }

    fn emit_event(
        &self,
        request: HostEventEmission,
        continuation: HostContinuation,
        context: &CallContext,
    ) -> Result<(), LuaHostError> {
        lock(&self.emissions).push(RecordedEmission {
            emission: request,
            continuation,
            context: context.clone(),
        });
        Ok(())
    }
}

#[test]
fn scoped_event_emission_resolves_options_and_returns_the_bounded_result() {
    let dispatcher = Arc::new(RecordingEmitDispatcher::new());
    let host_dispatcher: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host_dispatcher);
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new()
        .with_app("events.app")
        .with_instance("events.instance")
        .with_run("events.run")
        .with_plugin("events.plugin");
    expect_ok(block_on(realm.load(
        &PackageSource::inline("return true", "@test/events/init.lua"),
        context.clone(),
    )));
    let value = expect_ok(block_on(realm.eval(
        r#"
        emitted = nil
        freya.async.spawn(function()
            local ok, reply = pcall(function()
                return freya.events.emit("chat.ping", { n = 1 }, { scope = "local", mode = "transform" })
            end)
            if ok then
                emitted = reply
            else
                emitted = { failed = tostring(reply) }
            end
        end)
        return true
        "#,
        "@test/events/emit",
        context.clone(),
    )));
    assert_eq!(value, HostValue::Bool(true));

    let recorded = dispatcher.take();
    assert_eq!(recorded.emission.name, "chat.ping");
    assert_eq!(recorded.emission.mode, LuaEventMode::Transform);
    assert_eq!(recorded.emission.scope, LuaEventScope::Local);
    assert_eq!(
        recorded.emission.payload,
        HostValue::map([("n".to_owned(), HostValue::Integer(1))])
    );
    assert_eq!(recorded.context.app_id(), Some("events.app"));
    assert_eq!(recorded.context.instance_id(), Some("events.instance"));
    assert_eq!(recorded.context.run_id(), Some("events.run"));
    assert_eq!(recorded.context.plugin_id(), Some("events.plugin"));
    assert!(!recorded.continuation.is_settled());

    assert!(recorded.continuation.complete(HostValue::map([
        ("invoked".to_owned(), HostValue::Integer(1)),
        ("stopped".to_owned(), HostValue::Bool(false)),
        ("failures".to_owned(), HostValue::Integer(0)),
        ("payload".to_owned(), HostValue::String("done".to_owned())),
    ])));
    let emitted = expect_ok(block_on(realm.eval(
        "return emitted",
        "@test/events/emitted",
        context.clone(),
    )));
    assert_eq!(emitted.get("invoked"), Some(&HostValue::Integer(1)));
    assert_eq!(
        emitted.get("payload"),
        Some(&HostValue::String("done".to_owned()))
    );

    // Invalid emit arguments are rejected before reaching the dispatcher.
    for source in [
        r#"freya.events.emit("", {})"#,
        r#"freya.events.emit("x", {}, { scope = "run" })"#,
        r#"freya.events.emit("x", {}, { mode = "observe" })"#,
        r#"freya.events.emit("x", {}, { extra = 1 })"#,
        r#"freya.events.emit("x", 7, "not a table")"#,
    ] {
        let wrapped = format!(
            "freya.async.spawn(function()\n  local ok = pcall(function() {source} end)\n  invalid = ok\nend)\nreturn true"
        );
        let value = expect_ok(block_on(realm.eval(
            wrapped.clone(),
            "@test/events/invalid-emit",
            context.clone(),
        )));
        assert_eq!(value, HostValue::Bool(true), "source: {source}");
        let invalid = expect_ok(block_on(realm.eval(
            "local value = invalid; invalid = nil; return value",
            "@test/events/invalid-result",
            context.clone(),
        )));
        assert_eq!(invalid, HostValue::Bool(false), "source: {source}");
    }
    assert_eq!(dispatcher.len(), 0);
    realm.shutdown();
}

#[test]
fn sdk_modules_are_immutable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new();
    for source in [
        r#"freya.prompt = nil"#,
        r#"freya.prompt.register = nil"#,
        r#"freya.hooks = nil"#,
        r#"freya.events.subscribe = nil"#,
        r#"freya.events.emit = nil"#,
        r#"freya.context = nil"#,
        r#"freya.context.register_service = nil"#,
        r#"freya.tools = nil"#,
        r#"freya.tools.register = nil"#,
        r#"freya.tools.invoke = nil"#,
        r#"freya.llm = nil"#,
        r#"freya.llm.generate = nil"#,
        r#"freya.app = nil"#,
        r#"freya.app.command = nil"#,
    ] {
        let error = expect_err(block_on(realm.eval(
            source,
            "@test/extensions/immutable",
            context.clone(),
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "source: {source}"
        );
        assert!(
            error.message().contains("read-only"),
            "source `{source}` must report read-only: {error}"
        );
    }
    realm.shutdown();
}

#[test]
fn staged_registrations_are_bounded_per_load() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());

    let boundary = format!(
        r#"
        for i = 1, {MAX_REGISTRATIONS_PER_LOAD} do
            freya.prompt.register({{ id = "staged." .. tostring(i) }}, function() return "x" end)
        end
        "#
    );
    let registrations = expect_ok(load_entry(&realm, &boundary));
    assert_eq!(
        registrations.registration_count(),
        MAX_REGISTRATIONS_PER_LOAD
    );

    let over = format!(
        r#"
        for i = 1, {} do
            freya.prompt.register({{ id = "over." .. tostring(i) }}, function() return "x" end)
        end
        "#,
        MAX_REGISTRATIONS_PER_LOAD + 1
    );
    let error = expect_err(load_entry(&realm, &over));
    assert_eq!(error.code(), LuaHostErrorCode::RegistrationInvalid);
    assert!(
        error.message().contains("at most"),
        "the registration budget diagnostic must name the bound: {error}"
    );

    // The rejected load rolled back its staged batch and callbacks.
    let clean = expect_ok(load_entry(
        &realm,
        r#"freya.prompt.register({ id = "clean" }, function() return "ok" end)"#,
    ));
    assert_eq!(clean.registration_count(), 1);
    realm.shutdown();
}
