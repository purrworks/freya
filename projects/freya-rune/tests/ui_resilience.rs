//! Real-runtime action resilience through the trusted Rune shell.
//!
//! These tests use the `freya-runtime` `test-support` stub-provider constructor
//! and drive the public `RuneShell` API without a window or GPU. They assert
//! that an action whose Lua effect commits but whose follow-up view render
//! fails surfaces a bounded diagnostic, releases the pending control guard and
//! leaves the next authorized action usable against the last committed tree.

use std::time::{Duration, Instant};

use freya_rune::{
    BridgeConfig, BridgeDiagnosticKind, RuneShell, ShellApp, ShellConfig, ShellState,
};
use freya_runtime::{LuaPackage, PackageSource, Runtime, RuntimeErrorCode, UiSnapshot};
use rune::{Env, Runtime as RuneRuntime};

const APP_ID: &str = "resilience.integration";

const APP_SOURCE: &str = r#"
local count = 0
local broken = false

freya.ui.view("resilience.main", { slot = "main", title = "Resilience" }, function()
    if broken then
        return {
            type = "column",
            key = "root",
            children = {
                { type = "text", key = "bad", text = "bad", unexpected = true }
            }
        }
    end
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "count", text = "count " .. count },
            { type = "button", key = "send", label = "Send", action = "send" }
        }
    }
end)

freya.ui.action("resilience.main", "send", function(arguments)
    count = count + 1
    if count == 1 then
        broken = true
    else
        broken = false
    end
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

fn click(rune: &mut RuneRuntime<ShellState>, key: &str) {
    if let Err(error) = rune.try_click(key) {
        panic!("clicking {key} failed: {error:?}");
    }
}

#[test]
fn action_with_invalid_view_render_surfaces_diagnostic_releases_guard_and_recovers() {
    let runtime = Runtime::for_test();
    let handle = runtime.handle();
    let package = LuaPackage::new(APP_ID, "1.0.0").with_source(PackageSource::inline(
        APP_SOURCE,
        "@resilience.integration/init.lua",
    ));
    let config = ShellConfig::new("Resilience Shell", (900.0, 600.0))
        .with_app(ShellApp::new("Resilience", package));
    let shell = match RuneShell::new(handle.clone(), config, BridgeConfig::default()) {
        Ok(shell) => shell,
        Err(error) => panic!("failed to build the rune shell: {error}"),
    };
    let controller = shell.controller();
    let size = shell.size();
    let mut rune = shell.into_app().headless_runtime(size, Env::default());
    let _changed = rune.frame(0.0);
    if let Err(error) = rune.state.launch_app(0) {
        panic!("launching the app failed: {error}");
    }
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.active_instance().is_some()
                && state.presentation().snapshot().is_some_and(|snapshot| {
                    snapshot.revision() == 1 && snapshot_has_text(snapshot, "count 0")
                })
        }),
        "the app did not publish its initial view"
    );
    let instance = match rune.state.active_instance() {
        Some(instance) => instance.clone(),
        None => panic!("the running app must expose its instance"),
    };
    let _changed = rune.frame(0.0);
    let send_key = "freya:resilience.main:send";

    click(&mut rune, send_key);
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.diagnostics().last().is_some_and(|diagnostic| {
                diagnostic.kind() == BridgeDiagnosticKind::ActionFailed
                    && diagnostic.runtime_code() == Some(RuntimeErrorCode::UiTreeInvalid)
            })
        }),
        "the invalid view render diagnostic did not reach the shell"
    );
    let failures = match handle.ui_render_failures(&instance) {
        Ok(failures) => failures,
        Err(error) => panic!("reading UI render failures failed: {error}"),
    };
    assert!(
        failures
            .iter()
            .any(|failure| failure.error().code() == RuntimeErrorCode::UiTreeInvalid),
        "the runtime must expose the failed view render diagnostic"
    );
    assert!(
        rune.state.presentation().snapshot().is_some_and(
            |snapshot| snapshot.revision() == 1 && snapshot_has_text(snapshot, "count 0")
        ),
        "a failed render must keep the last committed tree and revision"
    );
    assert_eq!(
        rune.state.presentation_state().pending_action(send_key),
        None,
        "the render failure diagnostic must release the pending control guard"
    );

    // The last committed tree's action token is still valid; the next action
    // renders a valid tree and advances the revision.
    click(&mut rune, send_key);
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() == 2 && snapshot_has_text(snapshot, "count 2")
            })
        }),
        "the next valid action did not recover after the failed render"
    );
    click(&mut rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.status() == &freya_rune::BridgeStatus::Idle
                && state.presentation().snapshot().is_none()
        }),
        "stopping the app did not return the shell to idle"
    );
    controller.shutdown();
}
