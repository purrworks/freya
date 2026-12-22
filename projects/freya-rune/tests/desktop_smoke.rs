//! End-to-end headless smoke tests for the `freya` desktop executable.
//!
//! The tests drive the same composition root the binary uses
//! (`freya_rune::desktop::build_shell` and
//! `freya_rune::desktop::start_builtin_demo`) against a real `freya-runtime`
//! instance through the `test-support` provider-less runtime constructor, the
//! real `RuntimeBridge`, the trusted `RuneShell` and Rune's headless runtime.
//! No display server, GPU or sleep-based race is involved: frames are pumped
//! until the cached shell state reflects the expected runtime snapshot.

use std::rc::Rc;
use std::time::{Duration, Instant};

use freya_rune::desktop;
use freya_rune::{BridgeConfig, ShellController, ShellState};
use freya_runtime::{
    HostValue, Runtime, RuntimeErrorCode, UiActionRequest, UiActionToken, UiNode, UiSlot,
    UiSnapshot,
};
use rune::a11y::Role as A11yRole;
use rune::{ElementInfo, Env, Key, KeyEvent, Mods, Runtime as RuneRuntime};

const ROOT_KEY: &str = "freya:freya.demo.main:root";
const HEADING_KEY: &str = "freya:freya.demo.main:heading";
const COUNT_KEY: &str = "freya:freya.demo.main:count";
const INCREMENT_KEY: &str = "freya:freya.demo.main:increment";
const ECHO_KEY: &str = "freya:freya.demo.main:echo";
const MESSAGE_KEY: &str = "freya:freya.demo.main:message";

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

fn required_element<'a>(elements: &'a [ElementInfo], key: &str) -> &'a ElementInfo {
    match element_with_key(elements, key) {
        Some(element) => element,
        None => panic!("missing rendered element {key}"),
    }
}

fn click(runtime: &mut RuneRuntime<ShellState>, key: &str) {
    if let Err(error) = runtime.try_click(key) {
        panic!("clicking {key} failed: {error:?}");
    }
}

fn a11y_node_with_role_and_label<'a>(
    nodes: &'a [(rune::a11y::NodeId, rune::a11y::Node)],
    role: A11yRole,
    label: &str,
) -> &'a rune::a11y::Node {
    for (_, node) in nodes {
        if node.role() == role && node.label() == Some(label) {
            return node;
        }
    }
    panic!("no accessibility node with role {role:?} and label {label:?}");
}

fn launch_demo_headless(runtime: &Runtime) -> (Rc<ShellController>, RuneRuntime<ShellState>) {
    let shell = match desktop::build_shell(runtime.handle()) {
        Ok(shell) => shell,
        Err(error) => panic!("failed to build the desktop shell: {error}"),
    };
    let controller = shell.controller();
    let size = shell.size();
    if let Err(error) = desktop::start_builtin_demo(&shell) {
        panic!("failed to submit the built-in demo launch: {error}");
    }
    let app = shell.into_app();
    (controller, app.headless_runtime(size, Env::default()))
}

fn wait_for_demo_snapshot(rune: &mut RuneRuntime<ShellState>, expected: &str) -> UiSnapshot {
    assert!(
        wait_for_state(rune, Duration::from_secs(15), |state| {
            state.active_instance().is_some()
                && state
                    .presentation()
                    .snapshot()
                    .is_some_and(|snapshot| snapshot_has_text(snapshot, expected))
        }),
        "the built-in demo app did not publish a snapshot containing {expected:?}"
    );
    match rune.state.presentation().snapshot() {
        Some(snapshot) => snapshot.clone(),
        None => panic!("the built-in demo app has no cached snapshot"),
    }
}

fn wait_for_idle(rune: &mut RuneRuntime<ShellState>) {
    assert!(
        wait_for_state(rune, Duration::from_secs(15), |state| {
            state.status() == &freya_rune::BridgeStatus::Idle
                && state.presentation().snapshot().is_none()
        }),
        "stopping the built-in demo app did not return the shell to idle"
    );
}

#[test]
fn builtin_desktop_shell_renders_demo_tree_and_roundtrips_button_action() {
    let runtime = Runtime::for_test();
    let (controller, mut rune) = launch_demo_headless(&runtime);
    let queue = controller.action_queue();
    assert_eq!(queue.capacity(), BridgeConfig::default().action_capacity());
    assert_eq!(queue.pending_len(), 0);

    let initial = wait_for_demo_snapshot(&mut rune, "Clicks: 0");
    assert_eq!(initial.revision(), 1);
    assert_eq!(initial.views().len(), 1);
    let view = &initial.views()[0];
    assert_eq!(
        view.contribution_id().as_str(),
        desktop::BUILTIN_DEMO_VIEW_ID
    );
    assert_eq!(view.slot(), UiSlot::Main);
    assert_eq!(view.title(), Some(desktop::BUILTIN_DEMO_APP_TITLE));
    assert!(
        rune.state.presentation().diagnostics().is_empty(),
        "the initial demo snapshot must not record bridge diagnostics"
    );
    assert_eq!(rune.state.apps().len(), 1);
    assert_eq!(
        rune.state.apps()[0].package_id(),
        desktop::BUILTIN_DEMO_APP_ID
    );
    assert_eq!(
        rune.state.apps()[0].title(),
        desktop::BUILTIN_DEMO_APP_TITLE
    );
    let initial_token =
        match snapshot_action_token(&initial, desktop::BUILTIN_DEMO_VIEW_ID, "increment") {
            Some(token) => token,
            None => panic!("the built-in demo snapshot has no increment action token"),
        };

    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    let root = required_element(&elements, "freya-shell:root");
    assert_eq!(root.role, "application");
    assert_eq!(root.label.as_deref(), Some("Freya"));
    let main_slot = required_element(&elements, "freya-shell:slot:main");
    assert_eq!(main_slot.role, "main");
    assert_eq!(main_slot.label.as_deref(), Some("Main"));
    let view_wrapper = required_element(&elements, "freya-shell:view:main:freya.demo.main");
    assert_eq!(view_wrapper.role, "group");
    assert_eq!(
        view_wrapper.label.as_deref(),
        Some(desktop::BUILTIN_DEMO_APP_TITLE)
    );
    let launcher = required_element(&elements, "freya-shell:launch:freya.demo");
    assert_eq!(launcher.role, "button");
    assert_eq!(launcher.label.as_deref(), Some("Launch Freya Demo"));

    let mapped_root = required_element(&elements, ROOT_KEY);
    assert_eq!(mapped_root.role, "group");
    assert_eq!(mapped_root.label.as_deref(), Some("Freya desktop demo"));
    let heading = required_element(&elements, HEADING_KEY);
    assert_eq!(heading.role, "text");
    assert_eq!(heading.text.as_deref(), Some("Freya desktop smoke app"));
    let count = required_element(&elements, COUNT_KEY);
    assert_eq!(count.role, "text");
    assert_eq!(count.text.as_deref(), Some("Clicks: 0"));
    let increment = required_element(&elements, INCREMENT_KEY);
    assert_eq!(increment.role, "button");
    assert_eq!(increment.label.as_deref(), Some("Increment"));
    assert!(increment.focusable);
    let echo = required_element(&elements, ECHO_KEY);
    assert_eq!(echo.role, "text");
    assert_eq!(echo.text.as_deref(), Some("Message: "));
    let message = required_element(&elements, MESSAGE_KEY);
    assert_eq!(message.role, "textbox");
    assert_eq!(message.label.as_deref(), Some("Message"));
    assert!(message.focusable);

    let accessibility = rune.accessibility_tree();
    let application =
        a11y_node_with_role_and_label(&accessibility.nodes, A11yRole::Application, "Freya");
    assert_eq!(application.label(), Some("Freya"));
    let increment_a11y =
        a11y_node_with_role_and_label(&accessibility.nodes, A11yRole::Button, "Increment");
    assert_eq!(increment_a11y.label(), Some("Increment"));
    let message_a11y =
        a11y_node_with_role_and_label(&accessibility.nodes, A11yRole::TextInput, "Message");
    assert_eq!(message_a11y.label(), Some("Message"));

    click(&mut rune, INCREMENT_KEY);
    let incremented = wait_for_demo_snapshot(&mut rune, "Clicks: 1");
    assert!(
        incremented.revision() > initial.revision(),
        "the authorized button action must publish a newer snapshot revision"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    let count = required_element(&elements, COUNT_KEY);
    assert_eq!(count.text.as_deref(), Some("Clicks: 1"));
    let latest_token =
        match snapshot_action_token(&incremented, desktop::BUILTIN_DEMO_VIEW_ID, "increment") {
            Some(token) => token,
            None => panic!("the incremented demo snapshot has no increment action token"),
        };
    assert_ne!(latest_token, initial_token);

    let stale_submission = queue.try_submit(UiActionRequest::new(initial_token, HostValue::Null));
    assert!(
        stale_submission.is_ok(),
        "the bounded action queue should accept the stale request for runtime rejection"
    );
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state
                .presentation()
                .last_diagnostic()
                .is_some_and(|diagnostic| {
                    diagnostic.runtime_code() == Some(RuntimeErrorCode::UiActionRejected)
                })
        }),
        "the stale token must be rejected as a UI action diagnostic"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert_eq!(
        required_element(&elements, COUNT_KEY).text.as_deref(),
        Some("Clicks: 1"),
        "a stale action must not mutate Lua state or replace the snapshot"
    );

    click(&mut rune, "freya-shell:stop");
    wait_for_idle(&mut rune);
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert!(
        element_with_key(&elements, COUNT_KEY).is_none()
            && element_with_key(&elements, INCREMENT_KEY).is_none(),
        "stopping the demo app must remove every mapped package element"
    );
    let placeholder = required_element(&elements, "freya-shell:empty:main");
    assert_eq!(placeholder.text.as_deref(), Some("No application running"));
    assert!(
        rune.state
            .presentation_state()
            .text_input(MESSAGE_KEY)
            .is_none(),
        "stopping the demo app must drop its local editor state"
    );

    let diagnostics_before_revoked = rune.state.presentation().diagnostics().len();
    let revoked = queue.try_submit(UiActionRequest::new(latest_token, HostValue::Null));
    assert!(
        revoked.is_ok(),
        "the action queue should accept the revoked token for runtime rejection"
    );
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation().diagnostics().len() > diagnostics_before_revoked
                && state
                    .presentation()
                    .last_diagnostic()
                    .is_some_and(|diagnostic| {
                        diagnostic.runtime_code() == Some(RuntimeErrorCode::UiActionRejected)
                    })
        }),
        "a token from the stopped instance must be rejected"
    );
    assert_eq!(
        rune.state.status(),
        &freya_rune::BridgeStatus::Idle,
        "a revoked token must not resurrect the stopped app"
    );
    assert!(rune.state.presentation().snapshot().is_none());

    click(&mut rune, "freya-shell:launch:freya.demo");
    let relaunched = wait_for_demo_snapshot(&mut rune, "Clicks: 0");
    assert_eq!(
        relaunched.revision(),
        1,
        "relaunching from the host launcher must start a fresh app instance"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert_eq!(
        required_element(&elements, COUNT_KEY).text.as_deref(),
        Some("Clicks: 0")
    );
    click(&mut rune, "freya-shell:stop");
    wait_for_idle(&mut rune);
    controller.shutdown();
}

#[test]
fn builtin_desktop_shell_roundtrips_text_input_action() {
    let runtime = Runtime::for_test();
    let (controller, mut rune) = launch_demo_headless(&runtime);
    let initial = wait_for_demo_snapshot(&mut rune, "Clicks: 0");
    let initial_revision = initial.revision();

    let _changed = rune.frame(0.0);
    click(&mut rune, MESSAGE_KEY);
    let _changed = rune.frame(0.0);
    assert_eq!(rune.presented_focus_key(), Some(MESSAGE_KEY));

    rune.key(KeyEvent {
        key: Key::Text("hello".to_owned()),
        mods: Mods::default(),
    });
    let _changed = rune.frame(0.0);
    match rune.state.presentation_state().text_input(MESSAGE_KEY) {
        Some(input) => {
            assert_eq!(input.text(), "hello");
            assert!(input.is_focused());
        }
        None => panic!("the built-in demo text input has no controlled editor state"),
    }
    assert_eq!(
        rune.state
            .presentation()
            .snapshot()
            .map(UiSnapshot::revision),
        Some(initial_revision),
        "local typing must not publish a snapshot before the action is submitted"
    );

    rune.key(KeyEvent::from(Key::Enter));
    let submitted = wait_for_demo_snapshot(&mut rune, "Message: hello");
    assert!(
        submitted.revision() > initial_revision,
        "the authorized text input action must publish a newer snapshot revision"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert_eq!(
        required_element(&elements, ECHO_KEY).text.as_deref(),
        Some("Message: hello")
    );
    assert_eq!(
        required_element(&elements, COUNT_KEY).text.as_deref(),
        Some("Clicks: 0"),
        "submitting text must not change the independent counter state"
    );
    assert_eq!(rune.presented_focus_key(), Some(MESSAGE_KEY));
    match rune.state.presentation_state().text_input(MESSAGE_KEY) {
        Some(input) => {
            assert_eq!(input.text(), "hello");
            assert_eq!(input.semantic_value(), Some("hello"));
            assert!(input.is_focused());
        }
        None => panic!("the built-in demo lost its controlled editor state after submit"),
    }

    click(&mut rune, "freya-shell:stop");
    wait_for_idle(&mut rune);
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert!(element_with_key(&elements, MESSAGE_KEY).is_none());
    assert!(rune
        .state
        .presentation_state()
        .text_input(MESSAGE_KEY)
        .is_none());
    assert_eq!(
        required_element(&elements, "freya-shell:empty:main")
            .text
            .as_deref(),
        Some("No application running")
    );
    controller.shutdown();
}
