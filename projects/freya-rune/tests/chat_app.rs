//! Headless Rune desktop and trusted-shell integration for the built-in Chat app.
//!
//! These tests drive the public desktop composition root and trusted Rune shell
//! with the real repository `bundles/chat` app and its private
//! `bundles/default-loop` plugin. They assert profile default-app composition
//! with the desktop scripted provider, launcher title/plugin wiring, rendered
//! Chat view and controlled UI send round trip, shell run strip model
//! streaming, steer receipt and cancellation with snapshot transcript updates,
//! and stale run/UI cleanup on stop without blocking the UI thread.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use freya_capabilities::{
    ProviderCatalog, ProviderConfig, ProviderSelection, ScriptedGate, ScriptedGenerator,
    ScriptedProviderAdapter,
};
use freya_rune::desktop::{
    compose_desktop, DesktopConfig, SCRIPTED_PROVIDER_ID, SCRIPTED_PROVIDER_MODEL,
    SCRIPTED_PROVIDER_MODEL_REF, SCRIPTED_PROVIDER_TEXT,
};
use freya_rune::{BridgeConfig, BridgeStatus, RuneShell, ShellApp, ShellConfig, ShellState};
use freya_runtime::{
    discover_packages, AppConfigSchemas, LuaPackage, ModelId, ModelSelection, PackageId, Profile,
    ProfileConfigAdapter, ProfileFileAdapter, ProfileId, ProfileName, ProfileStore, ProviderId,
    RunInputSequence, RunState, Runtime, UiNode, UiSlot, UiSnapshot,
};
use rune::{ElementInfo, Env, Key, KeyEvent, Mods, Runtime as RuneRuntime};

const CHAT_ID: &str = "freya.chat";
const CHAT_VIEW_ID: &str = "chat.main";
const LOOP_ID: &str = "freya.default-loop";
const EMPTY_STATE_TEXT: &str =
    "No messages yet. Type a message and send it, or run the chat command.";

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let counter = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-rune-chat-app-{label}-{}-{counter}",
            std::process::id()
        ));
        expect_ok(fs::create_dir_all(&path), "create test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn workspace_bundles_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("bundles")
}

fn package_id(value: &str) -> PackageId {
    expect_ok(PackageId::new(value), "valid package id")
}

fn profile_id(value: &str) -> ProfileId {
    expect_ok(ProfileId::new(value), "valid profile id")
}

fn profile_name(value: &str) -> ProfileName {
    expect_ok(ProfileName::new(value), "valid profile name")
}

fn model_selection(provider: &str, model: &str) -> ModelSelection {
    ModelSelection::new(
        expect_ok(ProviderId::new(provider), "valid provider id"),
        expect_ok(ModelId::new(model), "valid model id"),
    )
}

fn write_chat_profile(path: &Path) {
    let profile = Profile::new(profile_id("selected"), profile_name("Selected"))
        .with_model(model_selection(
            SCRIPTED_PROVIDER_ID,
            SCRIPTED_PROVIDER_MODEL,
        ))
        .with_default_app(package_id(CHAT_ID));
    let mut store = ProfileStore::new();
    expect_ok(
        store.create_profile(profile, &AppConfigSchemas::new()),
        "create chat profile",
    );
    expect_ok(
        store.select_profile(&profile_id("selected")),
        "select profile",
    );
    expect_ok(
        ProfileFileAdapter::new(path).save(&store),
        "save chat profile",
    );
}

fn chat_launch_packages() -> (LuaPackage, Vec<LuaPackage>) {
    let discovered = expect_ok(
        discover_packages(&[workspace_bundles_root()]),
        "discover built-in bundles",
    );
    let bundle = expect_ok(
        discovered.assemble_bundle(&package_id(CHAT_ID)),
        "assemble built-in chat bundle",
    );
    let plugin_ids: Vec<&str> = bundle
        .plugins()
        .iter()
        .map(|plugin| plugin.id().as_str())
        .collect();
    assert_eq!(plugin_ids, vec![LOOP_ID]);
    bundle.launch_packages()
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

fn element_with_key<'a>(elements: &'a [ElementInfo], key: &str) -> Option<&'a ElementInfo> {
    elements
        .iter()
        .find(|element| element.key.as_deref() == Some(key))
}

fn click(rune: &mut RuneRuntime<ShellState>, key: &str) {
    if let Err(error) = rune.try_click(key) {
        panic!("clicking {key} failed: {error:?}");
    }
}

fn focus_and_type(rune: &mut RuneRuntime<ShellState>, key: &str, text: &str) {
    click(rune, key);
    let _changed = rune.frame(0.0);
    rune.key(KeyEvent {
        key: Key::Text(text.to_owned()),
        mods: Mods::default(),
    });
    let _changed = rune.frame(0.0);
}

fn press_enter(rune: &mut RuneRuntime<ShellState>) {
    rune.key(KeyEvent::from(Key::Enter));
}

fn node_texts(node: &UiNode, texts: &mut Vec<String>) {
    match node {
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Panel { children, .. }
        | UiNode::Scroll { children, .. } => {
            for child in children {
                node_texts(child, texts);
            }
        }
        UiNode::Text { text, .. } => texts.push(text.clone()),
        UiNode::Button { label, .. } => texts.push(label.clone()),
        UiNode::Spacer { .. }
        | UiNode::Divider { .. }
        | UiNode::TextInput { .. }
        | UiNode::Select { .. }
        | UiNode::Checkbox { .. }
        | UiNode::Image { .. } => {}
    }
}

fn snapshot_texts(snapshot: &UiSnapshot) -> Vec<String> {
    let mut texts = Vec::new();
    for view in snapshot.views() {
        node_texts(view.tree().root(), &mut texts);
    }
    texts
}

fn snapshot_has_text(snapshot: &UiSnapshot, expected: &str) -> bool {
    snapshot_texts(snapshot).iter().any(|text| text == expected)
}

fn node_by_key<'a>(node: &'a UiNode, key: &str) -> Option<&'a UiNode> {
    match node {
        UiNode::Column {
            key: node_key,
            children,
            ..
        }
        | UiNode::Row {
            key: node_key,
            children,
            ..
        }
        | UiNode::Panel {
            key: node_key,
            children,
            ..
        }
        | UiNode::Scroll {
            key: node_key,
            children,
            ..
        } => {
            if node_key.as_str() == key {
                return Some(node);
            }
            children.iter().find_map(|child| node_by_key(child, key))
        }
        UiNode::Button { key: node_key, .. }
        | UiNode::TextInput { key: node_key, .. }
        | UiNode::Select { key: node_key, .. }
        | UiNode::Checkbox { key: node_key, .. }
        | UiNode::Spacer { key: node_key, .. }
        | UiNode::Divider { key: node_key, .. }
        | UiNode::Text { key: node_key, .. }
        | UiNode::Image { key: node_key, .. } => (node_key.as_str() == key).then_some(node),
    }
}

fn snapshot_text_input_value(snapshot: &UiSnapshot, key: &str) -> Option<String> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::TextInput { value, .. }) => Some(value.clone().unwrap_or_default()),
            _ => None,
        })
}

#[test]
fn desktop_composes_chat_default_app_with_scripted_profile_and_ui_send_round_trip() {
    assert_eq!(SCRIPTED_PROVIDER_MODEL_REF, "scripted/freya.local");
    let directory = TestDirectory::new("desktop-compose");
    let profile_path = directory.path().join("profiles.json");
    write_chat_profile(&profile_path);
    let composition = expect_ok(
        compose_desktop(
            &DesktopConfig::new()
                .with_package_root(workspace_bundles_root())
                .with_profile_path(&profile_path),
        ),
        "compose desktop with built-in chat app",
    );
    assert!(!composition.uses_builtin_demo());
    assert!(composition.packages().get(&package_id(CHAT_ID)).is_some());
    assert!(composition
        .packages()
        .get(&package_id("freya.automation"))
        .is_some());
    assert_eq!(composition.bundles().len(), 2);
    let bundle_ids: Vec<&str> = composition
        .bundles()
        .iter()
        .map(|bundle| bundle.app_id().as_str())
        .collect();
    assert_eq!(bundle_ids, vec!["freya.automation", "freya.chat"]);
    let automation_bundle = &composition.bundles()[0];
    assert_eq!(automation_bundle.launcher_title(), "Freya Automation");
    assert!(
        automation_bundle.plugins().is_empty(),
        "the second reference app bundle must not carry private plugins"
    );
    let bundle = &composition.bundles()[1];
    assert_eq!(bundle.app_id().as_str(), CHAT_ID);
    assert_eq!(bundle.launcher_title(), "Freya Chat");
    let plugin_ids: Vec<&str> = bundle
        .plugins()
        .iter()
        .map(|plugin| plugin.id().as_str())
        .collect();
    assert_eq!(plugin_ids, vec![LOOP_ID]);
    assert_eq!(
        composition
            .default_app_bundle()
            .map(|bundle| bundle.app_id().as_str()),
        Some(CHAT_ID)
    );
    let provider = composition
        .provider()
        .unwrap_or_else(|| panic!("the configured scripted provider must bind"));
    assert_eq!(provider.provider_id(), SCRIPTED_PROVIDER_ID);
    assert_eq!(provider.model(), SCRIPTED_PROVIDER_MODEL_REF);
    let shell_config = composition.shell_config();
    assert_eq!(shell_config.apps().len(), 2);
    assert_eq!(shell_config.apps()[0].title(), "Freya Automation");
    assert_eq!(shell_config.apps()[0].package_id(), "freya.automation");
    assert!(shell_config.apps()[0].plugins().is_empty());
    assert_eq!(shell_config.apps()[1].title(), "Freya Chat");
    assert_eq!(shell_config.apps()[1].package_id(), CHAT_ID);
    assert_eq!(shell_config.apps()[1].plugins().len(), 1);
    assert_eq!(shell_config.apps()[1].plugins()[0].id().as_str(), LOOP_ID);

    let shell = expect_ok(composition.build_shell(), "build desktop shell");
    let controller = shell.controller();
    let size = shell.size();
    expect_ok(
        composition.start_default_app(&shell),
        "submit default app launch",
    );
    let mut rune = shell.into_app().headless_runtime(size, Env::default());
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            matches!(state.status(), BridgeStatus::Running(_))
                && state.presentation().snapshot().is_some_and(|snapshot| {
                    snapshot.views().iter().any(|view| {
                        view.contribution_id().as_str() == CHAT_VIEW_ID
                            && view.slot() == UiSlot::Main
                            && view.title() == Some("Chat")
                    }) && snapshot_has_text(snapshot, EMPTY_STATE_TEXT)
                })
        }),
        "the default Chat app did not publish its initial view through the bridge"
    );
    let _changed = rune.frame(0.0);
    let elements = rune.elements();
    assert!(
        element_with_key(&elements, "freya-shell:slot:main").is_some(),
        "the host main slot must exist"
    );
    assert!(
        element_with_key(&elements, "freya:chat.main:composer-input").is_some(),
        "the Chat composer input must render inside the main slot"
    );
    assert!(
        element_with_key(&elements, "freya:chat.main:send-button").is_some(),
        "the Chat Send button must render inside the main slot"
    );
    assert!(
        element_with_key(&elements, "freya:chat.main:clear-button").is_some(),
        "the Chat clear button must render inside the main slot"
    );

    // Compose through the real controlled text input and Return action.
    focus_and_type(&mut rune, "freya:chat.main:composer-input", "hello chat");
    press_enter(&mut rune);
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot_text_input_value(snapshot, "composer-input").as_deref()
                    == Some("hello chat")
            })
        }),
        "the composer action did not update the controlled draft"
    );
    let revision = rune
        .state
        .presentation()
        .snapshot()
        .map(UiSnapshot::revision)
        .unwrap_or(0);

    // Send runs the default loop synchronously through the scripted provider
    // selected by the profile, and the Chat view renders the transcript.
    click(&mut rune, "freya:chat.main:send-button");
    let expected_assistant = format!("Assistant: {SCRIPTED_PROVIDER_TEXT}");
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot.revision() > revision
                    && snapshot_has_text(snapshot, "You: hello chat")
                    && snapshot_has_text(snapshot, &expected_assistant)
                    && snapshot_has_text(snapshot, "Status: Completed")
            })
        }),
        "the Chat UI send did not append the user/assistant transcript and completed status"
    );
    let snapshot = rune
        .state
        .presentation()
        .snapshot()
        .cloned()
        .unwrap_or_else(|| panic!("the chat app must keep its committed snapshot"));
    assert_eq!(
        snapshot_texts(&snapshot)
            .iter()
            .filter(|text| text.as_str() == "You: hello chat")
            .count(),
        1
    );
    assert_eq!(
        snapshot_texts(&snapshot)
            .iter()
            .filter(|text| text.as_str() == expected_assistant)
            .count(),
        1
    );
    assert_eq!(
        snapshot_text_input_value(&snapshot, "composer-input").as_deref(),
        Some("")
    );
    assert!(!snapshot_has_text(&snapshot, EMPTY_STATE_TEXT));
    assert!(rune.state.run().is_none(), "UI actions are not runs");

    click(&mut rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut rune, Duration::from_secs(15), |state| {
            state.status() == &BridgeStatus::Idle && state.presentation().snapshot().is_none()
        }),
        "stopping the Chat app did not clear the shell snapshot"
    );
    controller.shutdown();
    drop(composition);
}

struct ChatShellFixture {
    gate: ScriptedGate,
    entered: Receiver<()>,
    controller: std::rc::Rc<freya_rune::ShellController>,
    rune: RuneRuntime<ShellState>,
    _runtime: Runtime,
}

impl ChatShellFixture {
    fn new(answer: &str) -> Self {
        let gate = ScriptedGate::new();
        let (entered_tx, entered) = channel();
        let generator = expect_ok(
            ScriptedGenerator::with_text(SCRIPTED_PROVIDER_MODEL_REF, answer),
            "scripted generator",
        )
        .with_gate(gate.clone())
        .with_entry_signal(entered_tx);
        let adapter = expect_ok(
            ScriptedProviderAdapter::from_scripted(SCRIPTED_PROVIDER_ID, generator),
            "scripted provider adapter",
        );
        let mut catalog = ProviderCatalog::new();
        expect_ok(
            catalog.register(SCRIPTED_PROVIDER_ID, Arc::new(adapter)),
            "register scripted adapter",
        );
        let selection = expect_ok(
            ProviderSelection::new(SCRIPTED_PROVIDER_ID, SCRIPTED_PROVIDER_MODEL),
            "provider selection",
        );
        let configured = expect_ok(
            catalog.resolve(&ProviderConfig::new(selection)),
            "resolve scripted provider",
        );
        let runtime = Runtime::new(configured.into_provider());
        let (app, plugins) = chat_launch_packages();
        let config = ShellConfig::new("Freya Chat Shell", (960.0, 680.0))
            .with_app(ShellApp::new("Freya Chat", app).with_plugins(plugins));
        let shell = expect_ok(
            RuneShell::new(runtime.handle(), config, BridgeConfig::default()),
            "build rune shell",
        );
        let controller = shell.controller();
        let rune = shell.headless_runtime(Env::new(false, 1.0));
        Self {
            gate,
            entered,
            controller,
            rune,
            _runtime: runtime,
        }
    }

    fn launch(&mut self) {
        expect_ok(self.rune.state.launch_app(0), "launch chat app");
        assert!(
            wait_for_state(&mut self.rune, Duration::from_secs(15), |state| {
                matches!(state.status(), BridgeStatus::Running(_))
                    && state
                        .presentation()
                        .snapshot()
                        .is_some_and(|snapshot| snapshot_has_text(snapshot, EMPTY_STATE_TEXT))
            }),
            "the Chat app did not launch through the bridge"
        );
    }

    fn compose(&mut self, text: &str) {
        focus_and_type(&mut self.rune, "freya:chat.main:composer-input", text);
        press_enter(&mut self.rune);
        assert!(
            wait_for_state(&mut self.rune, Duration::from_secs(15), |state| {
                state.presentation().snapshot().is_some_and(|snapshot| {
                    snapshot_text_input_value(snapshot, "composer-input").as_deref() == Some(text)
                })
            }),
            "the composer action did not commit the draft before the run"
        );
    }

    fn start_chat_run(&mut self) {
        focus_and_type(&mut self.rune, "freya-shell:run:command-input", "chat");
        press_enter(&mut self.rune);
        assert!(
            wait_for_state(&mut self.rune, Duration::from_secs(15), |state| {
                state.run().is_some()
            }),
            "the shell run strip did not present the started chat run"
        );
        match self.entered.recv_timeout(Duration::from_secs(15)) {
            Ok(()) => {}
            Err(error) => panic!("the scripted provider was not entered: {error}"),
        }
    }
}

impl Drop for ChatShellFixture {
    fn drop(&mut self) {
        self.controller.shutdown();
    }
}

#[test]
fn chat_shell_run_strip_streams_events_steers_and_updates_the_transcript() {
    let mut fixture = ChatShellFixture::new("streamed shell answer");
    fixture.launch();
    fixture.compose("run from shell");
    fixture.start_chat_run();

    // The UI thread remains responsive while the model provider is gated and
    // the run strip can accept a steer input with a real receipt.
    assert!(fixture
        .rune
        .state
        .run()
        .is_some_and(|run| run.state() == RunState::Running && run.can_steer()));
    focus_and_type(
        &mut fixture.rune,
        "freya-shell:run:steer-input",
        "focus shell",
    );
    press_enter(&mut fixture.rune);
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state
                .run()
                .is_some_and(|run| run.last_steer_sequence() == Some(RunInputSequence::FIRST))
        }),
        "the steer input did not produce a run receipt in the shell"
    );

    fixture.gate.open();
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state
                .run()
                .is_some_and(|run| run.state() == RunState::Completed && run.is_closed())
        }),
        "the gated chat run did not complete and close its transient stream"
    );
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot_has_text(snapshot, "You: run from shell")
                    && snapshot_has_text(snapshot, "Assistant: streamed shell answer")
                    && snapshot_has_text(snapshot, "Status: Completed")
                    && snapshot_text_input_value(snapshot, "composer-input").as_deref() == Some("")
            })
        }),
        "the completed chat turn did not update the presented transcript"
    );
    let run = fixture
        .rune
        .state
        .run()
        .unwrap_or_else(|| panic!("the completed run presentation must remain visible"));
    assert!(
        run.stream_text().contains("streamed shell answer"),
        "the run strip stream text must show the model stream: {:?}",
        run.stream_text()
    );
    let labels: Vec<String> = run.events().iter().map(|event| event.label()).collect();
    assert!(
        labels.iter().any(|label| label == "state: running"),
        "{labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "state: completed"),
        "{labels:?}"
    );
    assert!(
        labels
            .iter()
            .any(|label| label.contains("stream text: streamed shell answer")),
        "model stream chunks must appear in the run strip events: {labels:?}"
    );
    assert_eq!(
        run.last_steer_sequence(),
        Some(RunInputSequence::FIRST),
        "the steer receipt stays presented on the terminal run"
    );
    let snapshot = fixture
        .rune
        .state
        .presentation()
        .snapshot()
        .cloned()
        .unwrap_or_else(|| panic!("the chat snapshot must remain presented"));
    assert_eq!(
        snapshot_texts(&snapshot)
            .iter()
            .filter(|text| text.as_str() == "You: run from shell")
            .count(),
        1
    );
    let _changed = fixture.rune.frame(0.0);
    let elements = fixture.rune.elements();
    let status = element_with_key(&elements, "freya-shell:run:status")
        .unwrap_or_else(|| panic!("the run strip status line must render"));
    assert!(
        status
            .text
            .as_deref()
            .is_some_and(|text| text.contains("completed")),
        "the run strip status must show the completed state: {:?}",
        status.text
    );
    let stream = element_with_key(&elements, "freya-shell:run:stream")
        .unwrap_or_else(|| panic!("the run strip stream line must render"));
    assert!(
        stream
            .text
            .as_deref()
            .is_some_and(|text| text.contains("streamed shell answer")),
        "the run strip must render bounded stream text: {:?}",
        stream.text
    );

    click(&mut fixture.rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state.status() == &BridgeStatus::Idle
                && state.presentation().snapshot().is_none()
                && state.run().is_none()
        }),
        "stopping the Chat app did not clear the snapshot and stale run state"
    );
}

#[test]
fn chat_shell_cancel_marks_cancelled_without_false_assistant_and_stop_cleans_up() {
    let mut fixture = ChatShellFixture::new("late shell answer");
    fixture.launch();
    fixture.compose("cancel from shell");
    fixture.start_chat_run();
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state
                .run()
                .is_some_and(|run| run.state() == RunState::Running && run.can_cancel())
        }),
        "the gated chat run must be cancellable from the run strip"
    );
    click(&mut fixture.rune, "freya-shell:run:cancel");
    fixture.gate.open();
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state
                .run()
                .is_some_and(|run| run.state() == RunState::Cancelled && run.is_closed())
        }),
        "the cancelled chat run did not reach the cancelled terminal state"
    );
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state.presentation().snapshot().is_some_and(|snapshot| {
                snapshot_has_text(snapshot, "Status: Cancelled")
                    && snapshot_has_text(snapshot, "You: cancel from shell")
                    && snapshot_has_text(snapshot, "Pending: none")
                    && !snapshot_texts(snapshot)
                        .iter()
                        .any(|text| text.contains("late shell answer"))
            })
        }),
        "cancellation must show cancelled status without a false assistant answer"
    );
    let snapshot = fixture
        .rune
        .state
        .presentation()
        .snapshot()
        .cloned()
        .unwrap_or_else(|| panic!("the cancelled chat snapshot must remain presented"));
    assert!(!snapshot_texts(&snapshot)
        .iter()
        .any(|text| text.starts_with("Assistant:")));
    assert_eq!(
        snapshot_texts(&snapshot)
            .iter()
            .filter(|text| text.as_str() == "You: cancel from shell")
            .count(),
        1
    );

    click(&mut fixture.rune, "freya-shell:stop");
    assert!(
        wait_for_state(&mut fixture.rune, Duration::from_secs(15), |state| {
            state.status() == &BridgeStatus::Idle
                && state.presentation().snapshot().is_none()
                && state.run().is_none()
        }),
        "stopping after cancellation must clear snapshot and stale run state"
    );
    let _changed = fixture.rune.frame(0.0);
    let elements = fixture.rune.elements();
    assert!(
        element_with_key(&elements, "freya:chat.main:composer-input").is_none(),
        "stopping must remove package slot elements"
    );
    assert!(
        element_with_key(&elements, "freya-shell:empty:main").is_some(),
        "the host slot placeholder must return after stop"
    );
}
