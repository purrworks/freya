//! Integration tests for the immutable `freya.ui` local asset lookup SDK.

mod common;

use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{
    CallContext, Cancellation, HostDispatcher, HostLlmRequest, HostLlmResponse, HostValue, LuaHost,
    LuaHostError, LuaHostErrorCode, PackageSource,
};

use common::{block_on, expect_err, expect_ok, test_dispatcher};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedLookup {
    name: String,
    app_id: Option<String>,
    instance_id: Option<String>,
    plugin_id: Option<String>,
}

#[derive(Default)]
struct AssetDispatcher {
    lookups: Mutex<Vec<RecordedLookup>>,
    cancel_first_lookup: bool,
    reject: bool,
}

impl AssetDispatcher {
    fn lookups(&self) -> Vec<RecordedLookup> {
        lock(&self.lookups).clone()
    }
}

impl HostDispatcher for AssetDispatcher {
    fn generate(
        &self,
        _request: HostLlmRequest,
        _context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        Err(LuaHostError::new(
            LuaHostErrorCode::HostUnavailable,
            "the asset dispatcher has no model provider",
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
            "the asset dispatcher has no tool registry",
        ))
    }

    fn resolve_ui_asset(
        &self,
        name: &str,
        context: &CallContext,
    ) -> Result<Option<String>, LuaHostError> {
        lock(&self.lookups).push(RecordedLookup {
            name: name.to_owned(),
            app_id: context.app_id().map(str::to_owned),
            instance_id: context.instance_id().map(str::to_owned),
            plugin_id: context.plugin_id().map(str::to_owned),
        });
        if self.reject {
            return Err(LuaHostError::new(
                LuaHostErrorCode::UiAssetRejected,
                "[CAPABILITY_DENIED] undeclared local_asset",
            ));
        }
        if self.cancel_first_lookup {
            context.cancellation().cancel();
        }
        match name {
            "logo" => Ok(Some("uiasset-logo-opaque".to_owned())),
            _ => Ok(None),
        }
    }
}

fn asset_context() -> CallContext {
    CallContext::new()
        .with_app("asset.app")
        .with_instance("asset.instance")
        .with_plugin("asset.plugin")
}

fn eval_asset(
    realm: &freya_lua_host::RealmHandle,
    source: &str,
) -> Result<HostValue, LuaHostError> {
    block_on(realm.eval(source, "@test/ui/assets.lua", asset_context()))
}

#[test]
fn freya_ui_asset_is_immutable_and_absent_defaults_report_host_unavailable() {
    let host = LuaHost::new(test_dispatcher());
    let realm = expect_ok(host.start_realm());
    for source in [
        "freya.ui.asset = function() end",
        "freya.ui = {}",
        "freya.ui.new_field = 1",
    ] {
        let error = expect_err(eval_asset(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "`{source}` must be read-only"
        );
        assert!(
            error.message().contains("read-only"),
            "`{source}` must explain immutability: {}",
            error.message()
        );
    }
    assert_eq!(
        expect_ok(eval_asset(
            &realm,
            "return type(freya.ui.asset) == 'function'"
        )),
        HostValue::Bool(true)
    );
    let error = expect_err(eval_asset(&realm, "return freya.ui.asset('logo')"));
    assert_eq!(error.code(), LuaHostErrorCode::HostUnavailable);
    realm.shutdown();
}

#[test]
fn lua_asset_lookup_returns_opaque_handles_nil_and_forwards_call_context() {
    let dispatcher = Arc::new(AssetDispatcher::default());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    assert_eq!(
        expect_ok(eval_asset(&realm, "return freya.ui.asset('logo')")),
        HostValue::String("uiasset-logo-opaque".to_owned())
    );
    assert_eq!(
        expect_ok(eval_asset(&realm, "return freya.ui.asset('missing')")),
        HostValue::Null
    );
    assert_eq!(
        dispatcher.lookups(),
        vec![
            RecordedLookup {
                name: "logo".to_owned(),
                app_id: Some("asset.app".to_owned()),
                instance_id: Some("asset.instance".to_owned()),
                plugin_id: Some("asset.plugin".to_owned()),
            },
            RecordedLookup {
                name: "missing".to_owned(),
                app_id: Some("asset.app".to_owned()),
                instance_id: Some("asset.instance".to_owned()),
                plugin_id: Some("asset.plugin".to_owned()),
            },
        ]
    );

    let registrations = expect_ok(block_on(realm.load(
        &PackageSource::inline(
            r#"
            freya.ui.view("asset.main", { slot = "main" }, function()
                return { type = "image", key = "logo", asset = freya.ui.asset("logo") }
            end)
            "#,
            "@test/ui/asset-view.lua",
        ),
        asset_context(),
    )));
    let rendered = expect_ok(block_on(realm.render_view(
        registrations.views[0].callback,
        HostValue::Null,
        asset_context(),
    )));
    assert_eq!(
        rendered.get("asset"),
        Some(&HostValue::String("uiasset-logo-opaque".to_owned()))
    );
    realm.shutdown();
}

#[test]
fn malformed_asset_names_and_dispatcher_rejections_map_to_stable_codes() {
    let dispatcher = Arc::new(AssetDispatcher::default());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    for source in [
        "return freya.ui.asset(42)",
        "return freya.ui.asset({})",
        "return freya.ui.asset(nil)",
    ] {
        let error = expect_err(eval_asset(&realm, source));
        assert_eq!(
            error.code(),
            LuaHostErrorCode::ValueInvalid,
            "`{source}` must reject a non-string name"
        );
    }
    for source in [
        "return freya.ui.asset('')",
        &format!("return freya.ui.asset('{}')", "x".repeat(129)),
    ] {
        let error = expect_err(eval_asset(&realm, source));
        assert_eq!(error.code(), LuaHostErrorCode::UiAssetRejected);
        assert_eq!(error.code().as_str(), "UI_ASSET_REJECTED");
    }
    assert!(
        dispatcher.lookups().is_empty(),
        "malformed names must be rejected before any host dispatch"
    );

    let rejecting = Arc::new(AssetDispatcher {
        reject: true,
        ..AssetDispatcher::default()
    });
    let host: Arc<dyn HostDispatcher> = rejecting.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(eval_asset(&realm, "return freya.ui.asset('logo')"));
    assert_eq!(error.code(), LuaHostErrorCode::UiAssetRejected);
    assert!(error.message().contains("CAPABILITY_DENIED"));
    assert_eq!(rejecting.lookups().len(), 1);
    realm.shutdown();
}

#[test]
fn a_cancelled_call_context_rejects_asset_lookup_before_and_after_dispatch() {
    let dispatcher = Arc::new(AssetDispatcher::default());
    let host: Arc<dyn HostDispatcher> = dispatcher.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let context = asset_context().with_cancellation(cancellation);
    let error = expect_err(block_on(realm.eval(
        "return freya.ui.asset('logo')",
        "@test/ui/assets-cancelled.lua",
        context,
    )));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert!(
        dispatcher.lookups().is_empty(),
        "a pre-cancelled context must not reach the dispatcher"
    );
    realm.shutdown();

    let cancelling = Arc::new(AssetDispatcher {
        cancel_first_lookup: true,
        ..AssetDispatcher::default()
    });
    let host: Arc<dyn HostDispatcher> = cancelling.clone();
    let host = LuaHost::new(host);
    let realm = expect_ok(host.start_realm());
    let error = expect_err(eval_asset(&realm, "return freya.ui.asset('logo')"));
    assert_eq!(error.code(), LuaHostErrorCode::Cancelled);
    assert_eq!(
        cancelling.lookups().len(),
        1,
        "the dispatcher ran before cancellation was observed"
    );
    realm.shutdown();
}
