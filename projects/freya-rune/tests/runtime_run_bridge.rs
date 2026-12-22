//! End-to-end run bridge tests against a real `freya-runtime` instance.
//!
//! These tests compose the trusted Rune shell with a real runtime and a gated
//! deterministic scripted model provider. They exercise the host start, steer
//! and cancel run commands, ordered transient run event delivery (including
//! runtime model streaming and custom host-emitted chunks/progress), bounded
//! presentation and terminal close semantics through the real bridge worker
//! and headless Rune UI.

use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use freya_capabilities::{
    ProviderCatalog, ProviderConfig, ProviderSelection, ScriptedGate, ScriptedGenerator,
    ScriptedProviderAdapter,
};
use freya_rune::{BridgeConfig, BridgeStatus, RuneShell, ShellApp, ShellConfig, ShellState};
use freya_runtime::{
    HostValue, LuaPackage, PackageSource, RunEventKind, RunInputSequence, RunState, RunStreamChunk,
    RunToolProgress, Runtime, RuntimeHandle,
};
use rune::{Env, Runtime as RuneRuntime};

const RUN_APP_SOURCE: &str = r#"
freya.ui.view("run.e2e.main", { slot = "main", title = "Run E2E" }, function()
    return {
        type = "column",
        key = "root",
        children = {
            { type = "text", key = "status", text = "ready" }
        }
    }
end)

freya.app.command("run", function(input)
    local reply = freya.llm.generate({
        prompt = "go",
        model = "scripted/model"
    })
    local steered = freya.run.take_input()
    return { text = reply.text, steered = steered ~= nil }
end)
"#;

fn expect_ok<T, E: std::fmt::Display>(result: Result<T, E>, label: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{label}: {error}"),
    }
}

fn app_package() -> LuaPackage {
    LuaPackage::new("run.e2e.app", "1.0.0").with_source(PackageSource::inline(
        RUN_APP_SOURCE,
        "@run.e2e.app/init.lua",
    ))
}

struct RunFixture {
    gate: ScriptedGate,
    entered: Receiver<()>,
    handle: RuntimeHandle,
    controller: std::rc::Rc<freya_rune::ShellController>,
    rune: RuneRuntime<ShellState>,
    _runtime: Runtime,
}

impl RunFixture {
    fn new() -> Self {
        let gate = ScriptedGate::new();
        let (entered_tx, entered) = channel();
        let generator = expect_ok(
            ScriptedGenerator::with_text("scripted/model", "answer"),
            "scripted generator",
        )
        .with_gate(gate.clone())
        .with_entry_signal(entered_tx);
        let adapter = expect_ok(
            ScriptedProviderAdapter::from_scripted("scripted", generator),
            "scripted adapter",
        );
        let mut catalog = ProviderCatalog::new();
        expect_ok(
            catalog.register("scripted", Arc::new(adapter)),
            "provider registration",
        );
        let config = ProviderConfig::new(expect_ok(
            ProviderSelection::new("scripted", "model"),
            "provider selection",
        ));
        let configured = expect_ok(catalog.resolve(&config), "provider resolution");
        let runtime = Runtime::new(configured.into_provider());
        let handle = runtime.handle();
        let shell_config = ShellConfig::new("Run E2E", (800.0, 600.0))
            .with_app(ShellApp::new("Run E2E", app_package()));
        let shell = expect_ok(
            RuneShell::new(handle.clone(), shell_config, BridgeConfig::default()),
            "rune shell",
        );
        let controller = shell.controller();
        let rune = shell.headless_runtime(Env::new(false, 1.0));
        Self {
            gate,
            entered,
            handle,
            controller,
            rune,
            _runtime: runtime,
        }
    }

    fn start_app(&mut self) {
        expect_ok(self.rune.state.launch_app(0), "launch app");
        assert!(
            wait_for_state(&mut self.rune, Duration::from_secs(15), |state| {
                matches!(state.status(), BridgeStatus::Running(_))
                    && state.presentation().snapshot().is_some()
            }),
            "the real runtime app did not start through the bridge"
        );
    }

    fn start_run(&mut self, command: &str) -> freya_runtime::RunId {
        expect_ok(
            self.rune.state.start_run(command, HostValue::Null),
            "start run",
        );
        assert!(
            wait_for_state(&mut self.rune, Duration::from_secs(15), |state| {
                state.run().is_some()
            }),
            "the run presentation did not reach the shell"
        );
        assert!(
            self.rune
                .state
                .run()
                .is_some_and(|run| run.run_id().as_str().starts_with("freya.run")),
            "the runtime allocated a run identity"
        );
        match self.entered.recv_timeout(Duration::from_secs(15)) {
            Ok(()) => {}
            Err(error) => panic!("the scripted provider was not entered: {error}"),
        }
        match self.rune.state.run() {
            Some(run) => run.run_id().clone(),
            None => panic!("the active run presentation disappeared"),
        }
    }
}

impl Drop for RunFixture {
    fn drop(&mut self) {
        self.controller.shutdown();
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

#[test]
fn real_runtime_run_streams_events_steers_and_completes_through_the_shell() {
    let mut fixture = RunFixture::new();
    fixture.start_app();
    let run = fixture.start_run("run");

    let chunk = expect_ok(
        RunStreamChunk::new("output", HostValue::String("custom".to_owned())),
        "stream chunk",
    );
    expect_ok(
        fixture
            .handle
            .emit_run_event(&run, RunEventKind::StreamChunk(chunk)),
        "emit stream chunk",
    );
    let progress = expect_ok(
        RunToolProgress::new("search", HostValue::String("indexing".to_owned())),
        "tool progress",
    );
    expect_ok(
        fixture
            .handle
            .emit_run_event(&run, RunEventKind::ToolProgress(progress)),
        "emit tool progress",
    );
    expect_ok(
        fixture
            .rune
            .state
            .steer_run(HostValue::String("focus on tests".to_owned())),
        "steer run",
    );
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state.run().is_some_and(|presented| {
                presented.last_steer_sequence() == Some(RunInputSequence::FIRST)
                    && presented
                        .events()
                        .iter()
                        .any(|event| event.label() == "tool search: indexing")
                    && presented
                        .events()
                        .iter()
                        .any(|event| event.label() == "stream output: custom")
            })
        }),
        "the steer receipt and custom run events did not reach the shell"
    );

    fixture.gate.open();
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state.run().is_some_and(|presented| {
                presented.state() == RunState::Completed
                    && presented.is_closed()
                    && presented.last_steer_sequence() == Some(RunInputSequence::FIRST)
            })
        }),
        "the completed run and closed stream did not reach the shell"
    );
    let presented = match fixture.rune.state.run() {
        Some(presented) => presented,
        None => panic!("the completed run presentation must remain visible"),
    };
    assert_eq!(presented.run_id(), &run);
    assert!(presented.is_terminal());
    assert!(!presented.can_steer());
    assert!(!presented.can_cancel());
    let labels = presented
        .events()
        .iter()
        .map(|event| event.label())
        .collect::<Vec<_>>();
    assert!(
        labels.iter().any(|label| label == "state: running"),
        "the automatic Running event must be replayed: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "state: completed"),
        "the terminal Completed event must be delivered: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "stream text: answer"),
        "runtime model streaming chunks must reach the shell: {labels:?}"
    );
    assert_eq!(presented.lagged_sequences(), 0);
    assert!(
        presented.stream_text().contains("custom") && presented.stream_text().contains("answer"),
        "string stream chunks must accumulate: {:?}",
        presented.stream_text()
    );
    assert!(presented.stream_text().len() <= freya_rune::MAX_RUN_STREAM_TEXT_BYTES);
}

#[test]
fn real_runtime_run_cancel_emits_cancelling_and_cancelled_events() {
    let mut fixture = RunFixture::new();
    fixture.start_app();
    let run = fixture.start_run("run");
    expect_ok(fixture.rune.state.cancel_run(), "cancel run");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state.run().is_some_and(|presented| {
                presented.state() == RunState::Cancelling || presented.state().is_terminal()
            })
        }),
        "the cancelling state did not reach the shell"
    );
    fixture.gate.open();
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state.run().is_some_and(|presented| {
                presented.state() == RunState::Cancelled && presented.is_closed()
            })
        }),
        "the cancelled terminal state and closed stream did not reach the shell"
    );
    let presented = match fixture.rune.state.run() {
        Some(presented) => presented,
        None => panic!("the cancelled run presentation must remain visible"),
    };
    assert_eq!(presented.run_id(), &run);
    let labels = presented
        .events()
        .iter()
        .map(|event| event.label())
        .collect::<Vec<_>>();
    assert!(
        labels.iter().any(|label| label == "state: cancelling"),
        "Cancelling event missing: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "state: cancelled"),
        "Cancelled event missing: {labels:?}"
    );
    assert!(
        fixture
            .rune
            .state
            .presentation()
            .active_instance()
            .is_some(),
        "cancelling a run must not stop the app instance"
    );
}
