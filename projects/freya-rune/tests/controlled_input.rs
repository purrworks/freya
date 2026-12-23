//! End-to-end headless test of controlled inputs against a real `freya-runtime` instance.
//!
//! The test uses the `freya-runtime` `test-support` stub-provider constructor so
//! no model dependency is needed. It launches a Lua app through [`RuneShell`],
//! types locally into a controlled text input without dispatching per
//! keystroke, submits it through the bounded action queue, and observes the
//! runtime re-render publish a new snapshot revision while the shell preserves
//! focus, caret and the rendered tree. An action submitted while an IME
//! composition is active verifies that a real runtime snapshot refresh does not
//! interrupt the preedit, and checkbox clicks verify boolean action payloads
//! and refreshed tokens.

use std::time::{Duration, Instant};

use freya_rune::{BridgeConfig, RuneShell, ShellApp, ShellConfig, ShellState};
use freya_runtime::{
    HostValue, LuaPackage, PackageSource, Runtime, UiActionRequest, UiActionToken, UiNode,
    UiSnapshot,
};
use rune::a11y::{Node as A11yNode, Role as A11yRole, Toggled};
use rune::{ElementInfo, Env, Ime, Key, KeyEvent, Mods, Runtime as RuneRuntime};

const APP_SOURCE: &str = r#"
local submitted = ""
local toggled = false

freya.ui.view("chat.main", { slot = "main", title = "Chat" }, function()
    return {
        type = "column",
        key = "root",
        label = "Chat",
        children = {
            { type = "text", key = "echo", text = "echo " .. submitted },
            { type = "text_input", key = "prompt", label = "Prompt", value = submitted, placeholder = "Write a message", action = "send" },
            { type = "text", key = "toggle", text = "toggle " .. tostring(toggled) },
            { type = "checkbox", key = "flag", label = "Flag", checked = toggled, action = "toggle" }
        }
    }
end)

freya.ui.action("chat.main", "send", function(arguments)
    submitted = arguments.value or ""
    return { submitted = submitted }
end)

freya.ui.action("chat.main", "toggle", function(arguments)
    toggled = arguments.checked == true
    return { toggled = toggled }
end)
"#;

fn wait_for_state(
    rune: &mut RuneRuntime<ShellState>,
    timeout: Duration,
    mut ready: impl FnMut(&ShellState) -> bool,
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

fn snapshot_has_text(snapshot: &UiSnapshot, expected: &str) -> bool {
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
    snapshot
        .views()
        .iter()
        .any(|view| node_has_text(view.tree().root(), expected))
}

fn node_action_token(node: &UiNode, node_key: &str) -> Option<UiActionToken> {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => children
            .iter()
            .find_map(|child| node_action_token(child, node_key)),
        UiNode::Button { key, action, .. }
        | UiNode::TextInput { key, action, .. }
        | UiNode::Select { key, action, .. }
        | UiNode::Checkbox { key, action, .. } => (key.as_str() == node_key).then_some(*action),
        UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::Text { .. }
        | UiNode::Image { .. } => None,
    }
}

fn snapshot_action_token(
    snapshot: &UiSnapshot,
    view_id: &str,
    node_key: &str,
) -> Option<UiActionToken> {
    snapshot
        .views()
        .iter()
        .filter(|view| view.contribution_id().as_str() == view_id)
        .find_map(|view| node_action_token(view.tree().root(), node_key))
}

fn element_with_key<'a>(elements: &'a [ElementInfo], key: &str) -> Option<&'a ElementInfo> {
    elements
        .iter()
        .find(|element| element.key.as_deref() == Some(key))
}

fn a11y_node_with_role_and_label<'a>(
    nodes: &'a [(rune::a11y::NodeId, A11yNode)],
    role: A11yRole,
    label: &str,
) -> &'a A11yNode {
    for (_, node) in nodes {
        if node.role() == role && node.label() == Some(label) {
            return node;
        }
    }
    panic!("no accessibility node with role {role:?} and label {label:?}");
}

#[test]
fn real_runtime_controlled_input_and_checkbox_roundtrip() {
    let runtime = Runtime::for_test();
    let package = LuaPackage::new("controlled.integration", "1.0.0").with_source(
        PackageSource::inline(APP_SOURCE, "@controlled.integration/init.lua"),
    );
    let config = ShellConfig::new("Controlled Integration", (900.0, 600.0))
        .with_app(ShellApp::new("Chat", package));
    let shell = match RuneShell::new(runtime.handle(), config, BridgeConfig::default()) {
        Ok(shell) => shell,
        Err(error) => panic!("failed to build the rune shell: {error}"),
    };
    let controller = shell.controller();
    let size = shell.size();
    let app = shell.into_app();
    let mut rune = app.headless_runtime(size, Env::default());
    let _changed = rune.frame(0.0);
    match rune.state.launch_app(0) {
        Ok(()) => {}
        Err(error) => panic!("launching the controlled app failed: {error}"),
    }
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.active_instance().is_some()
                && state
                    .presentation()
                    .snapshot()
                    .is_some_and(|snapshot| snapshot_has_text(snapshot, "echo "))
        }),
        "the real runtime app did not publish its initial controlled view"
    );
    let _changed = rune.frame(0.0);
    let prompt_key = "freya:chat.main:prompt";
    let flag_key = "freya:chat.main:flag";
    let elements = rune.elements();
    let prompt = match element_with_key(&elements, prompt_key) {
        Some(element) => element,
        None => panic!("the controlled text input was not rendered"),
    };
    assert_eq!(prompt.role, "textbox");
    assert_eq!(prompt.label.as_deref(), Some("Prompt"));
    let initial_revision = match rune.state.presentation().snapshot() {
        Some(snapshot) => snapshot.revision(),
        None => panic!("the controlled app has no snapshot"),
    };

    if let Err(error) = rune.try_click(prompt_key) {
        panic!("focusing the controlled input failed: {error:?}");
    }
    let _changed = rune.frame(0.0);
    assert_eq!(rune.presented_focus_key(), Some(prompt_key));
    rune.key(KeyEvent {
        key: Key::Text("hello".to_owned()),
        mods: Mods::default(),
    });
    let _changed = rune.frame(0.0);
    match rune.state.presentation_state().text_input(prompt_key) {
        Some(input) => {
            assert_eq!(input.text(), "hello");
            assert_eq!(input.selection(), (5, 5));
            assert!(input.is_focused());
        }
        None => panic!("the shell has no controlled text input state"),
    }
    let still_initial = rune
        .state
        .presentation()
        .snapshot()
        .map(UiSnapshot::revision);
    assert_eq!(
        still_initial,
        Some(initial_revision),
        "local edits must not publish a snapshot before the action is submitted"
    );

    rune.key(KeyEvent::from(Key::Enter));
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() > initial_revision && snapshot_has_text(snapshot, "echo hello")
            })
        }),
        "the authorized text input action did not re-render a newer snapshot"
    );
    let _changed = rune.frame(0.0);
    assert_eq!(rune.presented_focus_key(), Some(prompt_key));
    let submitted_revision = match rune.state.presentation().snapshot() {
        Some(snapshot) => snapshot.revision(),
        None => panic!("the controlled app lost its snapshot after submit"),
    };
    match rune.state.presentation_state().text_input(prompt_key) {
        Some(input) => {
            assert_eq!(input.text(), "hello");
            assert_eq!(input.selection(), (5, 5));
            assert_eq!(input.semantic_value(), Some("hello"));
            assert!(input.is_focused());
        }
        None => panic!("the shell lost its controlled text input state after submit"),
    }

    // Compose with an input method and trigger a real-runtime snapshot refresh
    // through the authorized action queue without moving UI focus away from the
    // text input. The preedit and local draft must survive the refresh.
    rune.key(KeyEvent {
        key: Key::Text("!".to_owned()),
        mods: Mods::default(),
    });
    let _changed = rune.frame(0.0);
    rune.ime(Ime::Preedit("か".to_owned(), Some((0, 3)), Vec::new()));
    let _changed = rune.frame(0.0);
    assert_eq!(rune.focused_preedit(), Some(("か", Some((0, 3)))));
    let flag_token = match rune
        .state
        .presentation()
        .snapshot()
        .and_then(|snapshot| snapshot_action_token(snapshot, "chat.main", "flag"))
    {
        Some(token) => token,
        None => panic!("the checkbox action token is missing from the snapshot"),
    };
    let request = UiActionRequest::new(
        flag_token,
        HostValue::map([("checked".to_owned(), HostValue::Bool(true))]),
    );
    match controller.action_queue().try_submit(request) {
        Ok(()) => {}
        Err(error) => panic!("submitting the checkbox action failed: {error}"),
    }
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() > submitted_revision
                    && snapshot_has_text(snapshot, "toggle true")
            })
        }),
        "the checkbox action submitted during composition did not publish a newer snapshot"
    );
    let _changed = rune.frame(0.0);
    assert_eq!(
        rune.focused_preedit(),
        Some(("か", Some((0, 3)))),
        "a real runtime snapshot refresh must not interrupt IME composition"
    );
    assert_eq!(rune.presented_focus_key(), Some(prompt_key));
    match rune.state.presentation_state().text_input(prompt_key) {
        Some(input) => {
            assert_eq!(input.text(), "hello!");
            assert_eq!(input.preedit().map(|(text, _)| text), Some("か"));
            assert!(input.is_composing());
        }
        None => panic!("the shell lost its controlled text input state during composition"),
    }
    rune.ime(Ime::Commit("日".to_owned()));
    let _changed = rune.frame(0.0);
    match rune.state.presentation_state().text_input(prompt_key) {
        Some(input) => {
            assert_eq!(input.text(), "hello!日");
            assert!(!input.is_composing());
        }
        None => panic!("the shell lost its controlled text input state after commit"),
    }
    rune.key(KeyEvent::from(Key::Enter));
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state
                .presentation()
                .snapshot()
                .is_some_and(|snapshot| snapshot_has_text(snapshot, "echo hello!日"))
        }),
        "the committed text did not submit with the refreshed text input token"
    );
    let _changed = rune.frame(0.0);
    assert_eq!(rune.presented_focus_key(), Some(prompt_key));
    match rune.state.presentation_state().text_input(prompt_key) {
        Some(input) => {
            assert_eq!(input.text(), "hello!日");
            assert_eq!(input.semantic_value(), Some("hello!日"));
            assert!(input.is_focused());
        }
        None => panic!("the shell lost its controlled text input state after commit submit"),
    }

    // UI checkbox clicks now act on the checked=true snapshot from the queued
    // action and submit the opposite boolean with fresh tokens.
    let a11y = rune.accessibility_tree();
    let flag = a11y_node_with_role_and_label(&a11y.nodes, A11yRole::CheckBox, "Flag");
    assert_eq!(flag.toggled(), Some(Toggled::True));
    if let Err(error) = rune.try_click(flag_key) {
        panic!("clicking the controlled checkbox failed: {error:?}");
    }
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state
                .presentation()
                .snapshot()
                .is_some_and(|snapshot| snapshot_has_text(snapshot, "toggle false"))
        }),
        "the checkbox action did not publish the untoggled snapshot"
    );
    let _changed = rune.frame(0.0);
    let a11y = rune.accessibility_tree();
    let flag = a11y_node_with_role_and_label(&a11y.nodes, A11yRole::CheckBox, "Flag");
    assert_eq!(flag.toggled(), Some(Toggled::False));
    if let Err(error) = rune.try_click(flag_key) {
        panic!("clicking the controlled checkbox again failed: {error:?}");
    }
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state
                .presentation()
                .snapshot()
                .is_some_and(|snapshot| snapshot_has_text(snapshot, "toggle true"))
        }),
        "the refreshed checkbox token did not publish the toggled snapshot"
    );
    let _changed = rune.frame(0.0);
    let a11y = rune.accessibility_tree();
    let flag = a11y_node_with_role_and_label(&a11y.nodes, A11yRole::CheckBox, "Flag");
    assert_eq!(flag.toggled(), Some(Toggled::True));

    controller.shutdown();
}
