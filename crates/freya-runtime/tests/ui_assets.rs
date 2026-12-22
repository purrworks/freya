//! End-to-end local UI asset ownership, capability, validation and lifecycle rules.
//!
//! These tests drive only public `RuntimeHandle` APIs. A Lua view resolves the
//! host-assigned lookup name through `freya.ui.asset(name)` and returns an
//! `image` node with the opaque handle. The host must register bounded RGBA8
//! pixels for the live activation and approve the `LocalAsset` capability;
//! removing an asset, revoking its capability or a failed render keeps the last
//! valid snapshot, and instances never see each other's assets.

mod common;

use std::sync::Arc;

use freya_capabilities::ScriptedGenerator;
use freya_runtime::{
    AppInstanceId, CapabilityDeclaration, CapabilityGrant, CapabilityRequest, HostValue,
    LuaPackage, PackageSource, Runtime, RuntimeErrorCode, UiActionRequest, UiActionToken, UiAsset,
    UiAssetId, UiAssetPixels, UiNode, UiSnapshot, UiTree,
};
use purr_kit::inference::Provider;

use common::{block_on, expect_ok};

const ASSET_ACTION_APP: &str = r#"
local ready = false
freya.ui.view("asset.main", { slot = "main", title = "Assets" }, function()
    if ready then
        local asset = freya.ui.asset("logo")
        return {
            type = "column",
            key = "root",
            children = {
                { type = "image", key = "logo", label = "Logo", asset = asset },
                { type = "button", key = "refresh", label = "Refresh", action = "refresh" }
            }
        }
    end
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "empty", text = "no image" },
            { type = "button", key = "refresh", label = "Refresh", action = "refresh" }
        }
    }
end)
freya.ui.action("asset.main", "refresh", function(arguments)
    local clear = arguments and arguments.clear
    ready = not clear
    return { ready = ready }
end)
"#;

const ASSET_ISOLATION_APP: &str = r#"
local ready = false
freya.app.command("refresh", function()
    ready = true
    freya.ui.invalidate("asset.main")
    return { refreshed = true }
end)
freya.ui.view("asset.main", { slot = "main", title = "Isolated" }, function()
    if not ready then
        return { type = "text", key = "waiting", text = "waiting" }
    end
    local asset = freya.ui.asset("logo")
    if asset then
        return { type = "image", key = "logo", label = "Logo", asset = asset }
    end
    return { type = "text", key = "missing", text = "missing asset" }
end)
"#;

fn expect_err<T, E>(result: Result<T, E>) -> E {
    match result {
        Ok(_) => panic!("expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn test_runtime() -> Runtime {
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "hi"));
    Runtime::new(Provider::new(Arc::new(generator)))
}

fn package(name: &str, source: &str) -> LuaPackage {
    LuaPackage::new(name, "1.0.0")
        .with_source(PackageSource::inline(source, format!("@{name}/init.lua")))
}

fn pixels(width: u32, height: u32, fill: u8) -> UiAssetPixels {
    let rgba = vec![fill; (width * height * 4) as usize];
    match UiAssetPixels::from_rgba(width, height, rgba) {
        Ok(pixels) => pixels,
        Err(error) => panic!("test pixels must be valid: {error}"),
    }
}

fn grant_local_asset(runtime: &Runtime, instance: &AppInstanceId, plugin: &str) {
    let _declared = expect_ok(runtime.declare_plugin_capabilities(
        instance,
        plugin,
        CapabilityDeclaration::new([CapabilityRequest::LocalAsset]),
    ));
    let _granted = expect_ok(runtime.approve_plugin_capabilities(
        instance,
        plugin,
        [CapabilityGrant::LocalAsset],
    ));
}

fn first_action_token(tree: &UiTree) -> UiActionToken {
    fn walk(node: &UiNode) -> Option<UiActionToken> {
        match node {
            UiNode::Column { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Panel { children, .. }
            | UiNode::Scroll { children, .. } => children.iter().find_map(walk),
            UiNode::Button { action, .. }
            | UiNode::TextInput { action, .. }
            | UiNode::Select { action, .. }
            | UiNode::Checkbox { action, .. } => Some(*action),
            UiNode::Spacer { .. }
            | UiNode::Divider { .. }
            | UiNode::Text { .. }
            | UiNode::Image { .. } => None,
        }
    }
    walk(tree.root()).unwrap_or_else(|| panic!("the test view has no action node"))
}

fn image_node(tree: &UiTree) -> Option<(UiAssetId, Option<String>)> {
    fn walk(node: &UiNode) -> Option<(UiAssetId, Option<String>)> {
        match node {
            UiNode::Column { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Panel { children, .. }
            | UiNode::Scroll { children, .. } => children.iter().find_map(walk),
            UiNode::Image { asset, label, .. } => Some((*asset, label.clone())),
            _ => None,
        }
    }
    walk(tree.root())
}

fn view_text(tree: &UiTree) -> Option<String> {
    fn walk(node: &UiNode) -> Option<String> {
        match node {
            UiNode::Column { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Panel { children, .. }
            | UiNode::Scroll { children, .. } => children.iter().find_map(walk),
            UiNode::Text { text, .. } => Some(text.clone()),
            _ => None,
        }
    }
    walk(tree.root())
}

fn dispatch(
    runtime: &Runtime,
    instance: &AppInstanceId,
    values: HostValue,
) -> Result<(), freya_runtime::RuntimeError> {
    let snapshot = expect_ok(runtime.ui_snapshot(instance));
    let token = first_action_token(snapshot.views()[0].tree());
    block_on(runtime.dispatch_ui_action(UiActionRequest::new(token, values)))
}

fn refresh(runtime: &Runtime, instance: &AppInstanceId, seen_revision: u64) -> UiSnapshot {
    expect_ok(block_on(runtime.run(instance, "refresh", HostValue::Null)));
    expect_ok(block_on(runtime.wait_ui_snapshot(instance, seen_revision)))
}

#[test]
fn a_lua_view_renders_a_host_registered_asset_and_fails_closed_until_approved() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.asset.action", ASSET_ACTION_APP), Vec::new()),
    ));
    let initial = expect_ok(runtime.ui_snapshot(&instance));
    assert_eq!(initial.revision(), 1);
    assert_eq!(
        view_text(initial.views()[0].tree()).as_deref(),
        Some("no image")
    );
    assert!(image_node(initial.views()[0].tree()).is_none());

    let asset_pixels = pixels(2, 1, 3);
    let asset_id = expect_ok(runtime.register_local_ui_asset(
        &instance,
        "lua.ui.asset.action",
        "logo",
        asset_pixels.clone(),
    ));

    // The asset is registered but the package has declared no LocalAsset
    // capability: the lookup fails, the render fails and the last valid tree
    // stays visible.
    expect_ok(dispatch(&runtime, &instance, HostValue::Null));
    let after_unapproved = expect_ok(runtime.ui_snapshot(&instance));
    assert_eq!(
        after_unapproved, initial,
        "an unapproved local asset lookup must keep the last valid snapshot"
    );

    // Declaring without host approval still grants nothing.
    expect_ok(runtime.declare_plugin_capabilities(
        &instance,
        "lua.ui.asset.action",
        CapabilityDeclaration::new([CapabilityRequest::LocalAsset]),
    ));
    expect_ok(dispatch(&runtime, &instance, HostValue::Null));
    assert_eq!(expect_ok(runtime.ui_snapshot(&instance)), initial);

    expect_ok(runtime.approve_plugin_capabilities(
        &instance,
        "lua.ui.asset.action",
        [CapabilityGrant::LocalAsset],
    ));
    expect_ok(dispatch(&runtime, &instance, HostValue::Null));
    let rendered = expect_ok(runtime.ui_snapshot(&instance));
    assert_eq!(rendered.revision(), 2);
    let tree = rendered.views()[0].tree();
    assert_eq!(image_node(tree), Some((asset_id, Some("Logo".to_owned()))));
    let asset = match tree.assets().get(&asset_id) {
        Some(asset) => asset,
        None => panic!("the committed snapshot must own the resolved asset data"),
    };
    assert_eq!(asset.width(), 2);
    assert_eq!(asset.height(), 1);
    assert_eq!(asset.rgba(), asset_pixels.rgba());

    // Removing the asset makes the next render fail closed while the previous
    // snapshot keeps its owned pixels.
    let before_removal = rendered.clone();
    expect_ok(runtime.unregister_local_ui_asset(&instance, "lua.ui.asset.action", "logo"));
    let unknown =
        expect_err(runtime.unregister_local_ui_asset(&instance, "lua.ui.asset.action", "logo"));
    assert_eq!(unknown.code(), RuntimeErrorCode::UiAssetInvalid);
    expect_ok(dispatch(&runtime, &instance, HostValue::Null));
    assert_eq!(expect_ok(runtime.ui_snapshot(&instance)), before_removal);
    assert_eq!(
        before_removal.views()[0].tree().assets().get(&asset_id),
        Some(&UiAsset::from_pixels(asset_id, pixels(2, 1, 3)))
    );

    // Re-registering the same name mints a fresh identity and pixels; the next
    // render publishes a new snapshot revision with the new asset.
    let replacement_id = expect_ok(runtime.register_local_ui_asset(
        &instance,
        "lua.ui.asset.action",
        "logo",
        pixels(1, 3, 9),
    ));
    assert_ne!(
        replacement_id, asset_id,
        "asset identities must never be reused"
    );
    expect_ok(dispatch(&runtime, &instance, HostValue::Null));
    let refreshed = expect_ok(runtime.ui_snapshot(&instance));
    assert_eq!(refreshed.revision(), 3);
    let tree = refreshed.views()[0].tree();
    assert_eq!(
        image_node(tree),
        Some((replacement_id, Some("Logo".to_owned())))
    );
    assert!(!tree.assets().contains_key(&asset_id));
    assert_eq!(
        tree.assets().get(&replacement_id).map(|asset| (
            asset.width(),
            asset.height(),
            asset.rgba()
        )),
        Some((1, 3, &[9u8; 12][..]))
    );

    // Clearing switches the view back to its text tree and drops the asset from
    // the committed snapshot.
    expect_ok(dispatch(
        &runtime,
        &instance,
        HostValue::map([("clear".to_owned(), HostValue::Bool(true))]),
    ));
    let cleared = expect_ok(runtime.ui_snapshot(&instance));
    assert_eq!(cleared.revision(), 4);
    assert_eq!(
        view_text(cleared.views()[0].tree()).as_deref(),
        Some("no image")
    );
    assert!(image_node(cleared.views()[0].tree()).is_none());
    assert!(cleared.views()[0].tree().assets().is_empty());

    expect_ok(block_on(runtime.stop_app(&instance)));
    let stopped = expect_err(runtime.register_local_ui_asset(
        &instance,
        "lua.ui.asset.action",
        "logo",
        pixels(1, 1, 1),
    ));
    assert_eq!(stopped.code(), RuntimeErrorCode::InstanceNotFound);
}

#[test]
fn revoking_local_asset_capability_revokes_registered_assets_and_fails_closed() {
    let runtime = test_runtime();
    let instance = expect_ok(block_on(
        runtime.start_app(package("lua.ui.asset.revoke", ASSET_ACTION_APP), Vec::new()),
    ));
    let asset_id = expect_ok(runtime.register_local_ui_asset(
        &instance,
        "lua.ui.asset.revoke",
        "logo",
        pixels(2, 2, 4),
    ));
    grant_local_asset(&runtime, &instance, "lua.ui.asset.revoke");
    expect_ok(dispatch(&runtime, &instance, HostValue::Null));
    let rendered = expect_ok(runtime.ui_snapshot(&instance));
    assert_eq!(rendered.revision(), 2);
    assert_eq!(
        image_node(rendered.views()[0].tree()),
        Some((asset_id, Some("Logo".to_owned())))
    );

    let revoked = expect_ok(runtime.revoke_plugin_capabilities(&instance, "lua.ui.asset.revoke"));
    assert_eq!(revoked, 1);
    let removed =
        expect_err(runtime.unregister_local_ui_asset(&instance, "lua.ui.asset.revoke", "logo"));
    assert_eq!(removed.code(), RuntimeErrorCode::UiAssetInvalid);

    expect_ok(dispatch(&runtime, &instance, HostValue::Null));
    assert_eq!(
        expect_ok(runtime.ui_snapshot(&instance)),
        rendered,
        "a revoked local asset capability must keep the last valid snapshot"
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn local_assets_are_isolated_per_instance_and_registration_errors_fail_closed() {
    let runtime = test_runtime();
    let first = expect_ok(block_on(
        runtime.start_app(package("lua.ui.asset.iso", ASSET_ISOLATION_APP), Vec::new()),
    ));
    let second = expect_ok(block_on(
        runtime.start_app(package("lua.ui.asset.iso", ASSET_ISOLATION_APP), Vec::new()),
    ));
    grant_local_asset(&runtime, &first, "lua.ui.asset.iso");
    grant_local_asset(&runtime, &second, "lua.ui.asset.iso");
    assert_eq!(expect_ok(runtime.ui_snapshot(&first)).revision(), 1);
    assert_eq!(expect_ok(runtime.ui_snapshot(&second)).revision(), 1);

    let first_id = expect_ok(runtime.register_local_ui_asset(
        &first,
        "lua.ui.asset.iso",
        "logo",
        pixels(2, 1, 1),
    ));
    let first_render = refresh(&runtime, &first, 1);
    assert_eq!(first_render.revision(), 2);
    assert_eq!(
        image_node(first_render.views()[0].tree()).map(|(id, _)| id),
        Some(first_id)
    );
    assert_eq!(
        first_render.views()[0]
            .tree()
            .assets()
            .get(&first_id)
            .map(UiAsset::rgba),
        Some(&[1u8; 8][..])
    );

    let second_render = refresh(&runtime, &second, 1);
    assert_eq!(second_render.revision(), 2);
    assert_eq!(
        view_text(second_render.views()[0].tree()).as_deref(),
        Some("missing asset"),
        "another instance must not resolve the first instance's asset"
    );
    assert!(image_node(second_render.views()[0].tree()).is_none());

    let second_id = expect_ok(runtime.register_local_ui_asset(
        &second,
        "lua.ui.asset.iso",
        "logo",
        pixels(1, 2, 2),
    ));
    assert_ne!(first_id, second_id);
    let second_render = refresh(&runtime, &second, 2);
    assert_eq!(second_render.revision(), 3);
    assert_eq!(
        second_render.views()[0]
            .tree()
            .assets()
            .get(&second_id)
            .map(UiAsset::rgba),
        Some(&[2u8; 8][..])
    );

    let duplicate = expect_err(runtime.register_local_ui_asset(
        &first,
        "lua.ui.asset.iso",
        "logo",
        pixels(1, 1, 3),
    ));
    assert_eq!(duplicate.code(), RuntimeErrorCode::UiAssetInvalid);
    for name in ["", "x".repeat(129).as_str()] {
        let error = expect_err(runtime.register_local_ui_asset(
            &first,
            "lua.ui.asset.iso",
            name,
            pixels(1, 1, 3),
        ));
        assert_eq!(error.code(), RuntimeErrorCode::UiAssetInvalid);
    }
    let unknown_plugin = expect_err(runtime.register_local_ui_asset(
        &first,
        "lua.missing.plugin",
        "logo",
        pixels(1, 1, 3),
    ));
    assert_eq!(unknown_plugin.code(), RuntimeErrorCode::CapabilityDenied);
    let invalid_pixels = match UiAssetPixels::from_rgba(2, 2, vec![0; 15]) {
        Ok(_) => panic!("mismatched RGBA byte length must be rejected"),
        Err(error) => error,
    };
    assert_eq!(invalid_pixels.code(), RuntimeErrorCode::UiAssetInvalid);
    let zero_pixels = match UiAssetPixels::from_rgba(0, 1, vec![]) {
        Ok(_) => panic!("zero dimensions must be rejected"),
        Err(error) => error,
    };
    assert_eq!(zero_pixels.code(), RuntimeErrorCode::UiAssetInvalid);

    // Stopping the first instance clears its assets; a fresh instance of the
    // same package starts without them.
    expect_ok(block_on(runtime.stop_app(&first)));
    let other_runtime = test_runtime();
    let foreign_instance = expect_ok(block_on(other_runtime.start_app(
        package("lua.ui.asset.foreign", ASSET_ISOLATION_APP),
        Vec::new(),
    )));
    let unknown_instance_error = expect_err(runtime.register_local_ui_asset(
        &foreign_instance,
        "lua.ui.asset.foreign",
        "logo",
        pixels(1, 1, 3),
    ));
    assert_eq!(
        unknown_instance_error.code(),
        RuntimeErrorCode::InstanceNotFound
    );
    expect_ok(block_on(other_runtime.stop_app(&foreign_instance)));
    let third = expect_ok(block_on(
        runtime.start_app(package("lua.ui.asset.iso", ASSET_ISOLATION_APP), Vec::new()),
    ));
    grant_local_asset(&runtime, &third, "lua.ui.asset.iso");
    let third_render = refresh(&runtime, &third, 1);
    assert_eq!(
        view_text(third_render.views()[0].tree()).as_deref(),
        Some("missing asset")
    );
    let stopped_error =
        expect_err(runtime.unregister_local_ui_asset(&first, "lua.ui.asset.iso", "logo"));
    assert_eq!(stopped_error.code(), RuntimeErrorCode::InstanceNotFound);

    expect_ok(block_on(runtime.stop_app(&second)));
    expect_ok(block_on(runtime.stop_app(&third)));
}
