//! Staging and isolation rules of the `freya.ui` Lua SDK.
//!
//! These tests drive a single Lua realm through its public `LuaHost` handle.
//! They assert that view and action registrations are staged with a load,
//! disappear completely when that load fails, never leak callbacks that a later
//! invocation could reach, and stay isolated between two realms that run the
//! same package source.

mod common;

use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue, LuaHost, LuaHostError,
    LuaHostErrorCode, LuaRegistrations, PackageSource, RealmHandle,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

const GOOD_SOURCE: &str = r#"
freya.ui.view("clean.view", { slot = "panel" }, function()
    return { marker = "clean-view" }
end)
freya.ui.action("clean.view", "go", function()
    return { marker = "clean-action" }
end)
"#;

fn load_entry(realm: &RealmHandle, source: &str) -> Result<LuaRegistrations, LuaHostError> {
    block_on(realm.load(
        &PackageSource::inline(source, "@test/ui/staging.lua"),
        CallContext::new(),
    ))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedInvalidation {
    view_id: String,
    instance_id: Option<String>,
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
            instance_id: context.instance_id().map(str::to_owned),
            plugin_id: context.plugin_id().map(str::to_owned),
        });
        Ok(())
    }
}

#[test]
fn a_failed_load_discards_every_staged_view_and_action_callback() {
    let cases = [
        (
            r#"
            freya.ui.view("staged.view", { slot = "main" }, function()
                return { marker = "view" }
            end)
            freya.ui.action("staged.view", "send", function()
                return { marker = "action" }
            end)
            error("the activation fails after staging UI")
            "#,
            LuaHostErrorCode::PackageInvalid,
        ),
        (
            r#"
            freya.ui.view("staged.view", { slot = "main" }, function()
                return { marker = "view" }
            end)
            freya.ui.action("staged.view", "send", function()
                return { marker = "action" }
            end)
            freya.ui.view("staged.view", { slot = "panel" }, function()
                return { marker = "duplicate view" }
            end)
            "#,
            LuaHostErrorCode::RegistrationInvalid,
        ),
        (
            r#"
            freya.ui.view("staged.view", { slot = "main" }, function()
                return { marker = "view" }
            end)
            freya.ui.action("staged.view", "send", function()
                return { marker = "action" }
            end)
            freya.ui.view("second.view", { slot = "panel" }, 42)
            "#,
            LuaHostErrorCode::RegistrationInvalid,
        ),
        (
            r#"freya.ui.view("broken.view", {"#,
            LuaHostErrorCode::PackageInvalid,
        ),
    ];

    for (source, expected_code) in cases {
        let host = LuaHost::new(test_dispatcher());
        let realm = expect_ok(host.start_realm());
        let error = expect_err(load_entry(&realm, source));
        assert_eq!(error.code(), expected_code, "source: {source}");

        let context = CallContext::new();
        let view_error = expect_err(block_on(realm.render_view(
            1,
            HostValue::Null,
            context.clone(),
        )));
        assert_eq!(
            view_error.code(),
            LuaHostErrorCode::UiViewNotFound,
            "a staged view callback from a failed load must not be invokable, source: {source}"
        );
        let action_error = expect_err(block_on(realm.invoke_ui_action(
            2,
            HostValue::Null,
            context.clone(),
        )));
        assert_eq!(
            action_error.code(),
            LuaHostErrorCode::UiActionNotFound,
            "a staged action callback from a failed load must not be invokable, source: {source}"
        );
        let plain_error = expect_err(block_on(realm.call_callback(
            1,
            HostValue::Null,
            context.clone(),
        )));
        assert_eq!(
            plain_error.code(),
            LuaHostErrorCode::CallbackNotFound,
            "a staged callback id from a failed load must not stay registered, source: {source}"
        );

        let alive = expect_ok(block_on(realm.eval(
            "return 'alive'",
            "@test/ui/alive",
            context.clone(),
        )));
        assert_eq!(alive, HostValue::String("alive".to_owned()));

        let registrations = expect_ok(load_entry(&realm, GOOD_SOURCE));
        assert_eq!(registrations.views.len(), 1);
        assert_eq!(registrations.actions.len(), 1);
        let rendered = expect_ok(block_on(realm.render_view(
            registrations.views[0].callback,
            HostValue::Null,
            context.clone(),
        )));
        assert_eq!(
            rendered.get("marker"),
            Some(&HostValue::String("clean-view".to_owned()))
        );
        let invoked = expect_ok(block_on(realm.invoke_ui_action(
            registrations.actions[0].callback,
            HostValue::Null,
            context,
        )));
        assert_eq!(
            invoked.get("marker"),
            Some(&HostValue::String("clean-action".to_owned()))
        );
        realm.shutdown();
    }
}

#[test]
fn a_failed_load_preserves_earlier_staged_callbacks_and_never_reissues_its_ids() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    let context = CallContext::new();
    let first = expect_ok(load_entry(&realm, GOOD_SOURCE));
    let first_view = first.views[0].callback;
    let first_action = first.actions[0].callback;

    let error = expect_err(load_entry(
        &realm,
        r#"
        freya.ui.view("failed.view", { slot = "main" }, function()
            return { marker = "failed-view" }
        end)
        freya.ui.action("failed.view", "send", function()
            return { marker = "failed-action" }
        end)
        error("the second load fails after staging UI")
        "#,
    ));
    assert_eq!(error.code(), LuaHostErrorCode::PackageInvalid);

    let rendered = expect_ok(block_on(realm.render_view(
        first_view,
        HostValue::Null,
        context.clone(),
    )));
    assert_eq!(
        rendered.get("marker"),
        Some(&HostValue::String("clean-view".to_owned())),
        "a later failed load must not drop an earlier load's staged callback"
    );
    let invoked = expect_ok(block_on(realm.invoke_ui_action(
        first_action,
        HostValue::Null,
        context.clone(),
    )));
    assert_eq!(
        invoked.get("marker"),
        Some(&HostValue::String("clean-action".to_owned()))
    );

    let failed_view_callback = first_view + 2;
    let failed_action_callback = failed_view_callback + 1;
    let missing_view = expect_err(block_on(realm.render_view(
        failed_view_callback,
        HostValue::Null,
        context.clone(),
    )));
    assert_eq!(missing_view.code(), LuaHostErrorCode::UiViewNotFound);
    let missing_action = expect_err(block_on(realm.invoke_ui_action(
        failed_action_callback,
        HostValue::Null,
        context,
    )));
    assert_eq!(missing_action.code(), LuaHostErrorCode::UiActionNotFound);
    realm.shutdown();
}

#[test]
fn two_realms_keep_their_staged_ui_state_and_invalidations_isolated() {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let host = LuaHost::new(dispatcher.clone());
    let realm_a = expect_ok(host.start_realm());
    let realm_b = expect_ok(host.start_realm());

    let source = |tag: &str| {
        format!(
            r#"
local tag = "{tag}"
local count = 0
freya.ui.view("iso.view", {{ slot = "main", title = "Iso" }}, function()
    return {{ tag = tag, count = count }}
end)
freya.ui.action("iso.view", "inc", function()
    count = count + 1
    freya.ui.invalidate("iso.view")
    return {{ count = count }}
end)
"#
        )
    };
    let regs_a = expect_ok(load_entry(&realm_a, &source("alpha")));
    let regs_b = expect_ok(load_entry(&realm_b, &source("beta")));
    assert_eq!(regs_a.views.len(), 1);
    assert_eq!(regs_b.views.len(), 1);

    let context_a = CallContext::new()
        .with_instance("instance.alpha")
        .with_plugin("plugin.alpha");
    let context_b = CallContext::new()
        .with_instance("instance.beta")
        .with_plugin("plugin.beta");

    let rendered_a = expect_ok(block_on(realm_a.render_view(
        regs_a.views[0].callback,
        HostValue::Null,
        context_a.clone(),
    )));
    let rendered_b = expect_ok(block_on(realm_b.render_view(
        regs_b.views[0].callback,
        HostValue::Null,
        context_b.clone(),
    )));
    assert_eq!(
        rendered_a.get("tag"),
        Some(&HostValue::String("alpha".to_owned()))
    );
    assert_eq!(
        rendered_b.get("tag"),
        Some(&HostValue::String("beta".to_owned()))
    );

    let action_a = expect_ok(block_on(realm_a.invoke_ui_action(
        regs_a.actions[0].callback,
        HostValue::Null,
        context_a.clone(),
    )));
    assert_eq!(action_a.get("count").and_then(HostValue::as_i64), Some(1));
    let action_b = expect_ok(block_on(realm_b.invoke_ui_action(
        regs_b.actions[0].callback,
        HostValue::Null,
        context_b.clone(),
    )));
    assert_eq!(action_b.get("count").and_then(HostValue::as_i64), Some(1));
    assert_eq!(
        dispatcher.invalidations(),
        vec![
            RecordedInvalidation {
                view_id: "iso.view".to_owned(),
                instance_id: Some("instance.alpha".to_owned()),
                plugin_id: Some("plugin.alpha".to_owned()),
            },
            RecordedInvalidation {
                view_id: "iso.view".to_owned(),
                instance_id: Some("instance.beta".to_owned()),
                plugin_id: Some("plugin.beta".to_owned()),
            },
        ],
        "every invalidation keeps the caller context of its own realm"
    );

    let rendered_a = expect_ok(block_on(realm_a.render_view(
        regs_a.views[0].callback,
        HostValue::Null,
        context_a,
    )));
    let rendered_b = expect_ok(block_on(realm_b.render_view(
        regs_b.views[0].callback,
        HostValue::Null,
        context_b.clone(),
    )));
    assert_eq!(rendered_a.get("count").and_then(HostValue::as_i64), Some(1));
    assert_eq!(rendered_b.get("count").and_then(HostValue::as_i64), Some(1));

    realm_a.shutdown();
    let after_close = expect_ok(block_on(realm_b.invoke_ui_action(
        regs_b.actions[0].callback,
        HostValue::Null,
        context_b.clone(),
    )));
    assert_eq!(
        after_close.get("count").and_then(HostValue::as_i64),
        Some(2),
        "closing one realm must not affect another realm's staged UI"
    );
    let rendered_b = expect_ok(block_on(realm_b.render_view(
        regs_b.views[0].callback,
        HostValue::Null,
        context_b,
    )));
    assert_eq!(rendered_b.get("count").and_then(HostValue::as_i64), Some(2));

    let error = expect_err(load_entry(
        &realm_b,
        r#"
        freya.ui.view("failed.view", { slot = "main" }, function()
            return { marker = "failed" }
        end)
        error("a failed load in the sibling realm")
        "#,
    ));
    assert_eq!(error.code(), LuaHostErrorCode::PackageInvalid);
    let still_works = expect_ok(block_on(realm_b.invoke_ui_action(
        regs_b.actions[0].callback,
        HostValue::Null,
        CallContext::new(),
    )));
    assert_eq!(
        still_works.get("count").and_then(HostValue::as_i64),
        Some(3),
        "a failed load in one realm must not disturb its earlier staged UI"
    );
    realm_b.shutdown();
}
