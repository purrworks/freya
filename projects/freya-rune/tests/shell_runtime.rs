//! End-to-end headless test of the trusted shell against a real `freya-runtime` instance.
//!
//! The test uses the `freya-runtime` `test-support` stub-provider constructor so no
//! model dependency is needed. It drives the public [`RuneShell`] API without a
//! window or GPU: launch via host chrome, slot composition, package action
//! through the bounded queue, snapshot wake, theme toggle and stop.

use std::time::{Duration, Instant};

use freya_rune::{BridgeConfig, RuneShell, ShellApp, ShellConfig, UiAppearance};
use freya_runtime::{LuaPackage, PackageSource, Runtime, UiSnapshot};
use rune::{tok, App, ElementInfo, Env, Runtime as RuneRuntime};

use freya_rune::ShellState;

const APP_SOURCE: &str = r#"
local count = 0
freya.ui.view("chat.main", { slot = "main", title = "Chat" }, function()
    return {
        type = "column",
        key = "root",
        label = "Chat",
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
    fn node_has_text(node: &freya_runtime::UiNode, expected: &str) -> bool {
        match node {
            freya_runtime::UiNode::Column { children, .. }
            | freya_runtime::UiNode::Row { children, .. }
            | freya_runtime::UiNode::Panel { children, .. }
            | freya_runtime::UiNode::Scroll { children, .. } => {
                children.iter().any(|child| node_has_text(child, expected))
            }
            freya_runtime::UiNode::Text { text, .. } => text == expected,
            freya_runtime::UiNode::Button { label, .. } => label == expected,
            freya_runtime::UiNode::Spacer { .. }
            | freya_runtime::UiNode::Divider { .. }
            | freya_runtime::UiNode::TextInput { .. }
            | freya_runtime::UiNode::Select { .. }
            | freya_runtime::UiNode::Checkbox { .. }
            | freya_runtime::UiNode::Image { .. } => false,
        }
    }
    snapshot
        .views()
        .iter()
        .any(|view| node_has_text(view.tree().root(), expected))
}

fn element_with_key<'a>(elements: &'a [ElementInfo], key: &str) -> Option<&'a ElementInfo> {
    elements
        .iter()
        .find(|element| element.key.as_deref() == Some(key))
}

fn click(runtime: &mut RuneRuntime<ShellState>, key: &str) {
    if let Err(error) = runtime.try_click(key) {
        panic!("clicking {key} failed: {error:?}");
    }
}

#[test]
fn real_runtime_shell_launches_composes_actions_themes_and_stops() {
    let runtime = Runtime::for_test();
    let package = LuaPackage::new("shell.integration", "1.0.0").with_source(PackageSource::inline(
        APP_SOURCE,
        "@shell.integration/init.lua",
    ));
    let config = ShellConfig::new("Freya Shell Integration", (900.0, 600.0))
        .with_app(ShellApp::new("Chat", package));
    let shell = match RuneShell::new(runtime.handle(), config, BridgeConfig::default()) {
        Ok(shell) => shell,
        Err(error) => panic!("failed to build the rune shell: {error}"),
    };
    let controller = shell.controller();
    let size = shell.size();
    let app: App<ShellState> = shell.into_app();
    let mut rune = app.headless_runtime(size, Env::default());
    let _changed = rune.frame(0.0);

    click(&mut rune, "freya-shell:launch:shell.integration");
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.active_instance().is_some()
                && state
                    .presentation()
                    .snapshot()
                    .is_some_and(|snapshot| snapshot_has_text(snapshot, "count 0"))
        }),
        "the real runtime app did not publish its initial snapshot to the shell"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert!(
        element_with_key(&elements, "freya-shell:slot:main").is_some(),
        "the main slot region must exist"
    );
    let count = match element_with_key(&elements, "freya:chat.main:count") {
        Some(element) => element,
        None => panic!("the mapped package text was not composed into the main slot"),
    };
    assert_eq!(count.text.as_deref(), Some("count 0"));
    let status = match element_with_key(&elements, "freya-shell:status") {
        Some(element) => element,
        None => panic!("the host status line must exist"),
    };
    assert!(
        status
            .text
            .as_deref()
            .is_some_and(|text| text.starts_with("Running ")),
        "host chrome must show the active instance identity"
    );

    click(&mut rune, "freya:chat.main:send");
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.active_instance().is_some()
                && state
                    .presentation()
                    .snapshot()
                    .is_some_and(|snapshot| snapshot_has_text(snapshot, "count 1"))
        }),
        "the authorized package action did not publish a new snapshot"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    let count = match element_with_key(&elements, "freya:chat.main:count") {
        Some(element) => element,
        None => panic!("the re-rendered package text was not composed into the main slot"),
    };
    assert_eq!(count.text.as_deref(), Some("count 1"));

    click(&mut rune, "freya-shell:appearance");
    assert_eq!(rune.state.appearance(), UiAppearance::Dark);
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    let root = match element_with_key(&elements, "freya-shell:root") {
        Some(element) => element,
        None => panic!("the shell root must exist"),
    };
    assert_eq!(root.fill, tok::theme(true).bg);

    click(&mut rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.status() == &freya_rune::BridgeStatus::Idle
                && state.presentation().snapshot().is_none()
        }),
        "stopping the app did not return the shell to idle"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert!(
        element_with_key(&elements, "freya:chat.main:count").is_none(),
        "stopping the app must remove package slot elements"
    );
    let placeholder = match element_with_key(&elements, "freya-shell:empty:main") {
        Some(element) => element,
        None => panic!("the host placeholder must return after stop"),
    };
    assert_eq!(placeholder.text.as_deref(), Some("No application running"));

    controller.shutdown();
}
