//! Integration tests for the staged `freya.ui` registration SDK and the
//! runtime UI invalidation capability seam.

mod common;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue, LuaHost,
    LuaHostError, LuaHostErrorCode, LuaRegistrations, PackageSource, RealmHandle, RealmLimits,
    ValueLimits,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

const UI_ENTRY: &str = r#"
freya.ui.view("chat.main", { slot = "main", title = "Chat" }, function()
    return { text = "main view" }
end)
freya.ui.view("chat.status", { slot = "status" }, function()
    return { text = "status view" }
end)
freya.ui.action("chat.main", "send", function(arguments)
    return { sent = arguments.text }
end)
freya.ui.action("chat.status", "retry", function()
    return { retrying = true }
end)
"#;

fn load_entry(realm: &RealmHandle, source: &str) -> Result<LuaRegistrations, LuaHostError> {
    block_on(realm.load(
        &PackageSource::inline(source, "@test/ui/entry.lua"),
        CallContext::new(),
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedInvalidation {
    view_id: String,
    app_id: Option<String>,
    instance_id: Option<String>,
    run_id: Option<String>,
    plugin_id: Option<String>,
}

#[derive(Default)]
struct RecordingDispatcher {
    invalidations: Mutex<Vec<RecordedInvalidation>>,
}

impl RecordingDispatcher {
    fn invalidations(&self) -> Vec<RecordedInvalidation> {
        lock(&self.invalidations).clone()
    }
}

impl HostDispatcher for RecordingDispatcher {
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

    fn invalidate_ui(&self, view_id: &str, context: &CallContext) -> Result<(), LuaHostError> {
        lock(&self.invalidations).push(RecordedInvalidation {
            view_id: view_id.to_owned(),
            app_id: context.app_id().map(str::to_owned),
            instance_id: context.instance_id().map(str::to_owned),
            run_id: context.run_id().map(str::to_owned),
            plugin_id: context.plugin_id().map(str::to_owned),
        });
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[test]
fn loading_an_entry_stages_views_and_actions_with_their_callbacks() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new().with_app("chat.app");
    let registrations = expect_ok(block_on(realm.load(
        &PackageSource::inline(UI_ENTRY, "@test/ui/init.lua"),
        context.clone(),
    )));

    assert_eq!(registrations.views.len(), 2);
    assert_eq!(registrations.views[0].id, "chat.main");
    assert_eq!(registrations.views[0].slot, "main");
    assert_eq!(registrations.views[0].title.as_deref(), Some("Chat"));
    assert_eq!(registrations.views[1].id, "chat.status");
    assert_eq!(registrations.views[1].slot, "status");
    assert_eq!(registrations.views[1].title, None);

    assert_eq!(registrations.actions.len(), 2);
    assert_eq!(registrations.actions[0].view_id, "chat.main");
    assert_eq!(registrations.actions[0].name, "send");
    assert_eq!(registrations.actions[1].view_id, "chat.status");
    assert_eq!(registrations.actions[1].name, "retry");

    let callbacks: BTreeSet<_> = registrations
        .views
        .iter()
        .map(|registration| registration.callback)
        .chain(
            registrations
                .actions
                .iter()
                .map(|registration| registration.callback),
        )
        .collect();
    assert_eq!(
        callbacks.len(),
        4,
        "every staged UI callback must have its own realm callback id"
    );

    let view_value = expect_ok(block_on(realm.call_callback(
        registrations.views[0].callback,
        HostValue::Null,
        context.clone(),
    )));
    assert_eq!(
        view_value.get("text"),
        Some(&HostValue::String("main view".to_owned()))
    );
    let arguments = HostValue::map([("text".to_owned(), HostValue::String("hello".to_owned()))]);
    let action_value = expect_ok(block_on(realm.call_callback(
        registrations.actions[0].callback,
        arguments,
        context,
    )));
    assert_eq!(
        action_value.get("sent"),
        Some(&HostValue::String("hello".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn ui_registrations_do_not_displace_other_registration_kinds() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.context.register_service("chat.service", function() return 1 end)
        freya.events.on("chat.event", function() return 2 end)
        freya.tools.register({ name = "chat.tool", description = "Chat tool" }, function()
            return 3
        end)
        freya.app.command("chat.command", function() return 4 end)
        freya.ui.view("chat.main", { slot = "main" }, function() return nil end)
        freya.ui.action("chat.main", "go", function() return nil end)
        "#,
    ));

    assert_eq!(registrations.services.len(), 1);
    assert_eq!(registrations.services[0].name, "chat.service");
    assert_eq!(registrations.events.len(), 1);
    assert_eq!(registrations.events[0].name, "chat.event");
    assert_eq!(registrations.tools.len(), 1);
    assert_eq!(registrations.tools[0].name, "chat.tool");
    assert_eq!(registrations.commands.len(), 1);
    assert_eq!(registrations.commands[0].name, "chat.command");
    assert_eq!(registrations.views.len(), 1);
    assert_eq!(registrations.views[0].id, "chat.main");
    assert_eq!(registrations.actions.len(), 1);
    realm.shutdown();
}

#[test]
fn ui_registrations_are_rejected_after_the_entry_chunk_finished() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new();
    let loaded = expect_ok(block_on(realm.load(
        &PackageSource::inline("return true", "@test/ui/init.lua"),
        context.clone(),
    )));
    assert!(loaded.views.is_empty());
    assert!(loaded.actions.is_empty());

    for expression in [
        r#"freya.ui.view("late.view", { slot = "main" }, function() return nil end)"#,
        r#"freya.ui.action("late.view", "press", function() return nil end)"#,
    ] {
        let error = expect_err(block_on(realm.eval(
            expression,
            "@test/ui/late",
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
fn invalid_ui_registrations_fail_closed_with_registration_invalid() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let oversized_id = "a".repeat(129);
    let cases = [
        (
            r#"freya.ui.view("", { slot = "main" }, function() end)"#.to_owned(),
            "view id",
        ),
        (
            r#"freya.ui.view(42, { slot = "main" }, function() end)"#.to_owned(),
            "view id",
        ),
        (
            r#"freya.ui.view(string.char(255), { slot = "main" }, function() end)"#.to_owned(),
            "view id",
        ),
        (
            format!(r#"freya.ui.view("{oversized_id}", {{ slot = "main" }}, function() end)"#),
            "view id",
        ),
        (
            r#"freya.ui.view("chat.main", nil, function() end)"#.to_owned(),
            "options",
        ),
        (
            r#"freya.ui.view("chat.main", {}, function() end)"#.to_owned(),
            "slot",
        ),
        (
            r#"freya.ui.view("chat.main", { slot = 7 }, function() end)"#.to_owned(),
            "slot",
        ),
        (
            r#"freya.ui.view("chat.main", { slot = "toast" }, function() end)"#.to_owned(),
            "slot",
        ),
        (
            r#"freya.ui.view("chat.main", { slot = "main", title = 7 }, function() end)"#
                .to_owned(),
            "title",
        ),
        (
            r#"freya.ui.view("chat.main", { slot = "main" })"#.to_owned(),
            "callback",
        ),
        (
            r#"freya.ui.view("chat.main", { slot = "main" }, function() end)
            freya.ui.view("chat.main", { slot = "panel" }, function() end)"#
                .to_owned(),
            "already",
        ),
        (
            r#"freya.ui.action("", "send", function() end)"#.to_owned(),
            "view id",
        ),
        (
            r#"freya.ui.action("chat.main", "", function() end)"#.to_owned(),
            "action name",
        ),
        (
            r#"freya.ui.action("chat.main", "send", function() end)
            freya.ui.action("chat.main", "send", function() end)"#
                .to_owned(),
            "already",
        ),
    ];
    for (source, expected_fragment) in cases {
        let error = expect_err(load_entry(&realm, &source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::RegistrationInvalid,
            "source: {source}"
        );
        assert!(
            error.message().contains(expected_fragment),
            "message `{}` did not contain `{expected_fragment}` for source: {source}",
            error.message()
        );
    }

    // A failed load drops its staged registrations; a later load starts clean.
    let registrations = expect_ok(load_entry(
        &realm,
        r#"
        freya.ui.view("chat.main", { slot = "main" }, function() return nil end)
        freya.ui.view("chat.panel", { slot = "panel" }, function() return nil end)
        freya.ui.action("chat.main", "send", function() return nil end)
        freya.ui.action("chat.panel", "send", function() return nil end)
        "#,
    ));
    assert_eq!(registrations.views.len(), 2);
    assert_eq!(registrations.actions.len(), 2);
    realm.shutdown();
}

#[test]
fn view_titles_are_bounded_by_the_realm_value_limits() {
    let limits = RealmLimits {
        value_limits: ValueLimits::new(16, 4096, 8),
        ..RealmLimits::default()
    };
    let host = expect_ok(LuaHost::with_limits(test_dispatcher(), limits));
    let realm = expect_ok(host.start_realm());

    let accepted = expect_ok(load_entry(
        &realm,
        r#"freya.ui.view("chat", { slot = "main", title = "12345678" }, function() end)"#,
    ));
    assert_eq!(accepted.views[0].title.as_deref(), Some("12345678"));

    let error = expect_err(load_entry(
        &realm,
        r#"freya.ui.view("chat", { slot = "main", title = "123456789" }, function() end)"#,
    ));
    assert_eq!(error.code(), LuaHostErrorCode::RegistrationInvalid);
    assert!(error.message().contains("title"));
    realm.shutdown();
}

#[test]
fn ui_invalidation_dispatches_through_the_host_capability_with_the_caller_context() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host_dispatcher: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host_dispatcher);
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new()
        .with_app("chat.app")
        .with_instance("chat.instance")
        .with_run("chat.run")
        .with_plugin("chat.plugin");

    let result = expect_ok(block_on(realm.eval(
        r#"freya.ui.invalidate("chat.main")"#,
        "@test/ui/invalidate",
        context.clone(),
    )));
    assert_eq!(result, HostValue::Null);
    assert_eq!(
        dispatcher.invalidations(),
        vec![RecordedInvalidation {
            view_id: "chat.main".to_owned(),
            app_id: Some("chat.app".to_owned()),
            instance_id: Some("chat.instance".to_owned()),
            run_id: Some("chat.run".to_owned()),
            plugin_id: Some("chat.plugin".to_owned()),
        }]
    );

    for expression in [
        r#"freya.ui.invalidate("")"#,
        r#"freya.ui.invalidate(string.rep("a", 129))"#,
        r#"freya.ui.invalidate(7)"#,
    ] {
        let error = expect_err(block_on(realm.eval(
            expression,
            "@test/ui/invalid-invalidate",
            context.clone(),
        )));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::RegistrationInvalid,
            "expression: {expression}"
        );
    }
    assert_eq!(
        dispatcher.invalidations().len(),
        1,
        "invalid view ids must not reach the host dispatcher"
    );

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let cancelled_context = CallContext::new()
        .with_app("chat.app")
        .with_instance("chat.instance")
        .with_cancellation(cancellation);
    let error = expect_err(block_on(realm.eval(
        r#"freya.ui.invalidate("chat.main")"#,
        "@test/ui/cancelled-invalidate",
        cancelled_context,
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert_eq!(
        dispatcher.invalidations().len(),
        1,
        "a cancelled invocation must not reach the host dispatcher"
    );
    realm.shutdown();
}

#[test]
fn the_default_host_capability_reports_ui_invalidation_unavailable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let error = expect_err(block_on(realm.eval(
        r#"freya.ui.invalidate("chat.main")"#,
        "@test/ui/invalidate-unavailable",
        CallContext::new().with_instance("chat.instance"),
    )));
    assert_eq!(error.code(), LuaHostErrorCode::HostUnavailable);
    realm.shutdown();
}
