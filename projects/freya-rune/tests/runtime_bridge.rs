//! End-to-end bridge test against a real `freya-runtime` instance.
//!
//! The test uses the `freya-runtime` `test-support` stub-provider constructor so
//! no model dependency is needed, then drives the real `RuntimeHandle` UI
//! snapshot, wait and action APIs through the bridge and Rune's headless
//! `Runtime`. The view maps the cached snapshot with the pure presentation
//! layer on the UI thread.

use std::rc::Rc;
use std::time::{Duration, Instant};

use freya_rune::{
    map_snapshot, BridgeConfig, BridgePresentation, BridgeStatus, BridgeUiState, MappedView,
    RuntimeBridge, UiActionQueue, UiAppearance,
};
use freya_runtime::{
    HostValue, LuaPackage, PackageSource, Runtime, RuntimeErrorCode, UiActionRequest,
    UiActionToken, UiNode, UiSnapshot,
};
use rune::{el, text, App, AppHandle, AppSpec, Cx, El, Env, Runtime as RuneRuntime};

const APP_SOURCE: &str = r#"
local count = 0
freya.ui.view("chat.main", { slot = "main", title = "Chat" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "count", text = "count " .. count },
            { type = "button", key = "send", label = "Send", action = "send" }
        }
    }
end)
freya.ui.action("chat.main", "send", function(arguments)
    count = count + 1
    return { count = count }
end)
"#;

#[derive(Default)]
struct IntegrationUiState {
    presentation: BridgePresentation,
    sink: Option<Rc<UiActionQueue>>,
}

impl BridgeUiState for IntegrationUiState {
    fn bridge_presentation_mut(&mut self) -> &mut BridgePresentation {
        &mut self.presentation
    }
}

fn integration_state() -> IntegrationUiState {
    IntegrationUiState::default()
}

fn integration_view(state: &IntegrationUiState, _cx: &mut Cx<IntegrationUiState>) -> El {
    let Some(snapshot) = state.presentation.snapshot() else {
        return text("idle");
    };
    let Some(sink) = &state.sink else {
        return text("no action sink");
    };
    let mapped = map_snapshot(snapshot, sink, UiAppearance::Light);
    let views: Vec<El> = mapped
        .into_views()
        .into_iter()
        .map(MappedView::into_tree)
        .collect();
    el().children(views)
}

fn test_app() -> (App<IntegrationUiState>, AppHandle<IntegrationUiState>) {
    let spec = AppSpec::new(
        "freya-rune-bridge-runtime-test",
        (320.0, 200.0),
        integration_state,
        integration_view,
    );
    let app = App::new(spec);
    let handle = app.handle();
    (app, handle)
}

fn first_action_token(node: &UiNode) -> Option<UiActionToken> {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => children.iter().find_map(first_action_token),
        UiNode::Button { action, .. }
        | UiNode::TextInput { action, .. }
        | UiNode::Select { action, .. }
        | UiNode::Checkbox { action, .. } => Some(*action),
        UiNode::Text { .. }
        | UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::Image { .. } => None,
    }
}

fn snapshot_token(snapshot: &UiSnapshot) -> Option<UiActionToken> {
    snapshot
        .views()
        .iter()
        .find_map(|view| first_action_token(view.tree().root()))
}

fn node_has_text(node: &UiNode, expected: &str) -> bool {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            children.iter().any(|child| node_has_text(child, expected))
        }
        UiNode::Text { text, .. } => text == expected,
        UiNode::Button { label, .. } => label == expected,
        UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::TextInput { .. }
        | UiNode::Select { .. }
        | UiNode::Checkbox { .. }
        | UiNode::Image { .. } => false,
    }
}

fn snapshot_has_text(snapshot: &UiSnapshot, expected: &str) -> bool {
    snapshot
        .views()
        .iter()
        .any(|view| node_has_text(view.tree().root(), expected))
}

fn wait_for_state(
    rune: &mut RuneRuntime<IntegrationUiState>,
    timeout: Duration,
    mut ready: impl FnMut(&IntegrationUiState) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let _changed = rune.frame(1.0 / 60.0);
        if ready(&rune.state) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
}

#[test]
fn real_runtime_bridge_wakes_snapshots_and_dispatches_actions() {
    let runtime = Runtime::for_test();
    let (app, handle) = test_app();
    let mut bridge = match RuntimeBridge::new(handle, runtime.handle(), BridgeConfig::default()) {
        Ok(bridge) => bridge,
        Err(error) => panic!("failed to start the runtime bridge: {error}"),
    };
    let mut rune = app.headless_runtime((320.0, 200.0), Env::default());
    rune.state.sink = Some(Rc::new(bridge.action_queue()));

    let package = LuaPackage::new("bridge.integration", "1.0.0").with_source(
        PackageSource::inline(APP_SOURCE, "@bridge.integration/init.lua"),
    );
    match bridge.start_app(package, Vec::new()) {
        Ok(()) => {}
        Err(error) => panic!("failed to submit start command: {error}"),
    }
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation.is_running()
                && state
                    .presentation
                    .snapshot()
                    .is_some_and(|snapshot| snapshot_has_text(snapshot, "count 0"))
        }),
        "the initial app snapshot did not reach the UI thread"
    );

    let (instance, first_revision, token) =
        match (&rune.state.presentation, rune.state.presentation.snapshot()) {
            (presentation, Some(snapshot)) => {
                let instance = match presentation.active_instance() {
                    Some(instance) => instance.clone(),
                    None => panic!("the running presentation must expose its instance"),
                };
                let token = match snapshot_token(snapshot) {
                    Some(token) => token,
                    None => panic!("the committed view must contain the send button token"),
                };
                (instance, snapshot.revision(), token)
            }
            _ => panic!("expected a running presentation snapshot"),
        };

    let request = UiActionRequest::new(
        token,
        HostValue::map(std::iter::empty::<(String, HostValue)>()),
    );
    match bridge.action_queue().try_submit(request) {
        Ok(()) => {}
        Err(error) => panic!("failed to enqueue the action: {error}"),
    }
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation.snapshot().is_some_and(|snapshot| {
                snapshot.revision() > first_revision && snapshot_has_text(snapshot, "count 1")
            })
        }),
        "the authorized action did not publish the re-rendered snapshot"
    );

    // The old token belongs to the previous revision and must be rejected; the
    // rejection surfaces as a diagnostic without replacing the last snapshot.
    match bridge
        .action_queue()
        .try_submit(UiActionRequest::new(token, HostValue::Null))
    {
        Ok(()) => {}
        Err(error) => panic!("failed to enqueue the stale action: {error}"),
    }
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation.diagnostics().iter().any(|diagnostic| {
                diagnostic.runtime_code() == Some(RuntimeErrorCode::UiActionRejected)
            })
        }),
        "the stale action was not rejected as a UI diagnostic"
    );
    assert_eq!(rune.state.presentation.active_instance(), Some(&instance));
    assert!(rune
        .state
        .presentation
        .snapshot()
        .is_some_and(|snapshot| snapshot_has_text(snapshot, "count 1")));

    match bridge.stop_app() {
        Ok(()) => {}
        Err(error) => panic!("failed to submit stop command: {error}"),
    }
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation.status() == &BridgeStatus::Idle
                && state.presentation.snapshot().is_none()
        }),
        "stopping the app did not clear the presentation"
    );
    assert_eq!(rune.state.presentation.active_instance(), None);
    bridge.shutdown();
}
