//! Real-runtime approval interaction through the trusted Rune shell and modal dialog.
//!
//! These tests use the `freya-runtime` `test-support` stub-provider constructor
//! and drive the real Lua `freya.approval.request` SDK, the runtime pending
//! interaction table, the background bridge watch, the trusted shell modal
//! dialog and the runtime resolution path end to end without a window or GPU.

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use freya_rune::{BridgeConfig, RuneShell, ShellApp, ShellConfig, ShellState};
use freya_runtime::{HostValue, LuaPackage, PackageSource, Runtime, RuntimeHandle, UiSnapshot};
use rune::a11y::Role as A11yRole;
use rune::{a11y::Node as A11yNode, Env, Runtime as RuneRuntime};

const APP_ID: &str = "approval.e2e.app";

const APP_SOURCE: &str = r#"
local status = "idle"
local decision = "pending"
local detail = "pending"

freya.ui.view("approval.e2e.main", { slot = "main", title = "Approval E2E" }, function()
    return {
        type = "column",
        key = "root",
        label = "Approval E2E",
        children = {
            { type = "text", key = "status", text = "status " .. status },
            { type = "text", key = "decision", text = "decision " .. decision },
            { type = "text", key = "detail", text = "detail " .. detail }
        }
    }
end)

freya.context.register_service("approval.start", function()
    status = "waiting"
    pcall(freya.ui.invalidate, "approval.e2e.main")
    freya.async.spawn(function()
        local ok, reply = pcall(function()
            return freya.approval.request({
                title = "Approve action",
                body = "Allow the action to run?"
            })
        end)
        if ok then
            decision = tostring(reply.decision)
            detail = tostring(reply.payload)
        else
            decision = "cancelled"
            detail = tostring(reply)
        end
        status = "done"
        pcall(freya.ui.invalidate, "approval.e2e.main")
    end)
    return { started = true }
end)
"#;

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    loop {
        let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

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

struct ApprovalFixture {
    handle: RuntimeHandle,
    controller: std::rc::Rc<freya_rune::ShellController>,
    rune: RuneRuntime<ShellState>,
    _runtime: Runtime,
}

impl ApprovalFixture {
    fn launch() -> Self {
        let runtime = Runtime::for_test();
        let handle = runtime.handle();
        let package = LuaPackage::new(APP_ID, "1.0.0")
            .provide("approval.start")
            .with_source(PackageSource::inline(
                APP_SOURCE,
                "@approval.e2e.app/init.lua",
            ));
        let config = ShellConfig::new("Approval E2E Shell", (900.0, 640.0))
            .with_app(ShellApp::new("Approval E2E", package));
        let shell = match RuneShell::new(handle.clone(), config, BridgeConfig::default()) {
            Ok(shell) => shell,
            Err(error) => panic!("failed to build the rune shell: {error}"),
        };
        let controller = shell.controller();
        let size = shell.size();
        let mut rune = shell.into_app().headless_runtime(size, Env::default());
        let _changed = rune.frame(0.0);
        if let Err(error) = rune.state.launch_app(0) {
            panic!("launching the approval app failed: {error}");
        }
        assert!(
            wait_for_state(&mut rune, Duration::from_secs(15), |state| {
                state.active_instance().is_some()
                    && state
                        .presentation()
                        .snapshot()
                        .is_some_and(|snapshot| snapshot_has_text(snapshot, "status idle"))
            }),
            "the approval app did not publish its initial view"
        );
        let instance = match rune.state.active_instance() {
            Some(instance) => instance.clone(),
            None => panic!("the approval app must expose its active instance"),
        };
        if let Err(error) =
            block_on(handle.call_service(&instance, "approval.start", HostValue::Null))
        {
            panic!("starting the approval service failed: {error}");
        }
        assert!(
            wait_for_state(&mut rune, Duration::from_secs(15), |state| {
                state.pending_interactions().len() == 1
                    && state
                        .presentation()
                        .snapshot()
                        .is_some_and(|snapshot| snapshot_has_text(snapshot, "status waiting"))
            }),
            "the Lua approval request did not reach the shell pending table"
        );
        let _changed = rune.frame(0.0);
        let elements = rune.elements();
        assert!(
            elements
                .iter()
                .any(|element| element.key.as_deref() == Some("freya-shell:dialog")),
            "the pending approval did not render the host modal dialog"
        );
        let a11y = rune.accessibility_tree();
        let dialog = a11y_node_with_role_and_label(&a11y.nodes, A11yRole::Dialog, "Approve action");
        assert!(dialog.is_modal(), "the approval dialog must be modal");
        assert_eq!(
            rune.presented_focus_key(),
            Some("freya-shell:dialog:approve"),
            "the approval dialog must focus its primary action button"
        );
        Self {
            handle,
            controller,
            rune,
            _runtime: runtime,
        }
    }

    fn finish(mut self, button_key: &str, decision: &str) {
        self.click(button_key);
        assert!(
            wait_for_state(&mut self.rune, Duration::from_secs(15), |state| {
                state.pending_interactions().is_empty()
                    && state.presentation().snapshot().is_some_and(|snapshot| {
                        snapshot_has_text(snapshot, "status done")
                            && snapshot_has_text(snapshot, &format!("decision {decision}"))
                    })
            }),
            "the Lua approval waiter did not resume with decision {decision}"
        );
        let _changed = self.rune.frame(0.0);
        assert!(
            self.rune
                .elements()
                .iter()
                .all(
                    |element| element.key.as_deref() != Some("freya-shell:dialog")
                        || element.exiting
                ),
            "the modal dialog did not disappear after resolution"
        );
        self.shutdown();
    }

    fn click(&mut self, key: &str) {
        if let Err(error) = self.rune.try_click(key) {
            panic!("clicking {key} failed: {error:?}");
        }
    }

    fn shutdown(self) {
        let controller = self.controller;
        controller.shutdown();
        let _ = self.handle;
    }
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
fn real_runtime_modal_approval_resolves_approve_deny_and_cancel() {
    let approve = ApprovalFixture::launch();
    approve.finish("freya-shell:dialog:approve", "approve");

    let deny = ApprovalFixture::launch();
    deny.finish("freya-shell:dialog:deny", "deny");

    let cancel = ApprovalFixture::launch();
    cancel.finish("freya-shell:dialog:cancel", "cancel");
}

#[test]
fn real_runtime_modal_approval_revocation_cancels_lua_waiter_and_clears_dialog() {
    let mut fixture = ApprovalFixture::launch();
    let token = match fixture.rune.state.pending_interactions().first() {
        Some(pending) => pending.token(),
        None => panic!("the approval request must be pending"),
    };
    assert!(
        fixture.handle.revoke_interaction_token(token),
        "the runtime must revoke the pending approval token"
    );
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state.pending_interactions().is_empty()
                && state.presentation().snapshot().is_some_and(|snapshot| {
                    snapshot_has_text(snapshot, "status done")
                        && snapshot_has_text(snapshot, "decision cancelled")
                })
        }),
        "revoking the pending approval did not resume Lua with a cancellation and clear the dialog"
    );
    let _changed = fixture.rune.frame(0.0);
    assert!(
        fixture
            .rune
            .elements()
            .iter()
            .all(|element| element.key.as_deref() != Some("freya-shell:dialog") || element.exiting),
        "the revoked approval dialog did not disappear"
    );
    fixture.shutdown();
}
