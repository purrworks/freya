//! Integration tests for the built-in `freya.chat` reference Lua app package.
//!
//! The tests discover the real repository `bundles/chat` app and the built-in
//! `bundles/default-loop` plugin, assemble the launchable bundle and drive the
//! app through its semantic `ui/v1` actions and app commands with a real
//! `Runtime` and deterministic generators. They assert bounded UI structure,
//! synchronous UI send, input rejection without state loss, model and tool
//! error status, tool-call turns and bounded model history, transient model
//! streaming and steer consumption on a real run, cancellation without a false
//! assistant answer, transcript bounds and clear reset, stop cleanup and
//! isolated app instances.

mod common;

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    discover_packages, AppInstanceId, CapabilityDeclaration, CapabilityGrant, CapabilityRequest,
    HostValue, LuaPackage, PackageId, PackageKind, PackageSource, RunEventKind, RunEventSequence,
    RunEventStreamOutcome, RunSteerRequest, Runtime, RuntimeErrorCode, UiActionRequest,
    UiActionToken, UiNode, UiSlot, UiSnapshot,
};
use purr_kit::inference::{
    FinishReason, GenerateResponse, Generator, ModelRef, ModelRequest, Outcome, Provider, Stream,
};
use purr_kit::message::{Content, Message, Part, Role, ToolArguments, ToolCall, ToolName};

use common::block_on;

const CHAT_ID: &str = "freya.chat";
const CHAT_VIEW_ID: &str = "chat.main";
const CHAT_TITLE: &str = "Freya Chat";
const LOOP_ID: &str = "freya.default-loop";
const DEFAULT_MODEL: &str = "scripted/freya.local";
const MAX_TRANSCRIPT_ENTRIES: usize = 32;
const MAX_MESSAGE_BYTES: usize = 4096;

const ECHO_TOOL_PLUGIN_SOURCE: &str = r#"
freya.tools.register({
    name = "echo",
    description = "Echo the text field",
    input_schema = {
        type = "object",
        properties = { text = { type = "string" } },
        required = { "text" }
    }
}, function(args)
    return { echoed = args.text }
end)
"#;

fn expect_ok_label<T, E: fmt::Display>(result: Result<T, E>, label: &str) -> T {
    common::expect_ok(result.map_err(|error| format!("{label}: {error}")))
}

fn expect_err<T, E: fmt::Display>(result: Result<T, E>, label: &str) -> E {
    match result {
        Ok(_) => panic!("{label}: expected an error, got a successful result"),
        Err(error) => error,
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn bundles_root() -> PathBuf {
    workspace_root().join("bundles")
}

fn package_id() -> PackageId {
    expect_ok_label(PackageId::new(CHAT_ID), "chat package id")
}

fn chat_launch_packages() -> (LuaPackage, Vec<LuaPackage>) {
    let discovered = expect_ok_label(
        discover_packages(&[bundles_root()]),
        "discover repository bundles",
    );
    let package = discovered
        .get(&package_id())
        .unwrap_or_else(|| panic!("the built-in {CHAT_ID} package must be discovered"));
    assert_eq!(package.kind(), PackageKind::App);
    assert_eq!(package.launcher_title(), CHAT_TITLE);
    let manifest = package.manifest();
    let ui = manifest
        .ui()
        .unwrap_or_else(|| panic!("the chat app manifest must declare ui/v1"));
    assert_eq!(ui.protocol_version().as_str(), "ui/v1");
    assert!(ui.declares_slot(UiSlot::Main));
    assert!(manifest
        .requires()
        .iter()
        .any(|service| service.as_str() == "freya.default_loop"));
    assert!(manifest
        .declarations()
        .commands()
        .iter()
        .any(|command| command.name() == "chat"));
    let bundle = expect_ok_label(
        discovered.assemble_bundle(&package_id()),
        "assemble chat bundle",
    );
    assert_eq!(bundle.app_id().as_str(), CHAT_ID);
    assert_eq!(bundle.launcher_title(), CHAT_TITLE);
    let plugin_ids: Vec<&str> = bundle
        .plugins()
        .iter()
        .map(|plugin| plugin.id().as_str())
        .collect();
    assert_eq!(
        plugin_ids,
        vec![LOOP_ID],
        "the chat bundle must carry the built-in default-loop private plugin"
    );
    bundle.launch_packages()
}

fn start_chat(runtime: &Runtime, extra_plugins: Vec<LuaPackage>) -> AppInstanceId {
    let (app, mut plugins) = chat_launch_packages();
    plugins.extend(extra_plugins);
    expect_ok_label(block_on(runtime.start_app(app, plugins)), "start chat app")
}

fn echo_tool_plugin() -> LuaPackage {
    LuaPackage::new("test.chat.echo-tools", "1.0.0").with_source(PackageSource::inline(
        ECHO_TOOL_PLUGIN_SOURCE,
        "@test.chat.echo-tools/init.lua",
    ))
}

fn grant_tool_call(runtime: &Runtime, instance: &AppInstanceId, plugin: &str) {
    let _subject = expect_ok_label(
        runtime.declare_plugin_capabilities(
            instance,
            plugin,
            CapabilityDeclaration::new([CapabilityRequest::ToolCall]),
        ),
        "declare tool capability",
    );
    let _grants = expect_ok_label(
        runtime.approve_plugin_capabilities(instance, plugin, [CapabilityGrant::ToolCall]),
        "approve tool capability",
    );
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn model_ref() -> ModelRef {
    expect_ok_label(ModelRef::new(DEFAULT_MODEL), "valid model ref")
}

fn text_response(text: &str) -> GenerateResponse {
    GenerateResponse {
        model: model_ref(),
        message: Message::assistant(text),
        finish: FinishReason::Stop,
        outcome: Outcome::default(),
        warnings: Vec::new(),
    }
}

fn tool_call_response(text: &str, calls: &[(&str, &str, &str)]) -> GenerateResponse {
    let parts: Vec<Part> = calls
        .iter()
        .map(|(id, name, arguments)| {
            let name = expect_ok_label(ToolName::new(*name), "valid tool name");
            let arguments = expect_ok_label(ToolArguments::new(arguments), "valid tool arguments");
            Part::ToolCall {
                call: ToolCall {
                    id: (*id).to_owned(),
                    name,
                    arguments,
                },
            }
        })
        .collect();
    let mut content_parts = Vec::new();
    if !text.is_empty() {
        content_parts.push(Part::Text {
            text: text.to_owned(),
        });
    }
    content_parts.extend(parts);
    GenerateResponse {
        model: model_ref(),
        message: Message {
            role: Role::Assistant,
            content: Content::new(content_parts),
            metadata: None,
        },
        finish: FinishReason::ToolCalls,
        outcome: Outcome::default(),
        warnings: Vec::new(),
    }
}

struct SequenceGenerator {
    responses: Mutex<VecDeque<GenerateResponse>>,
    requests: Mutex<Vec<ModelRequest>>,
    models: Mutex<Vec<ModelRef>>,
    gate: Option<ScriptedGate>,
    entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl SequenceGenerator {
    fn new(
        responses: impl IntoIterator<Item = GenerateResponse>,
        gate: Option<ScriptedGate>,
        entered: Option<std::sync::mpsc::Sender<()>>,
    ) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
            models: Mutex::new(Vec::new()),
            gate,
            entered: Mutex::new(entered),
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        lock(&self.requests).clone()
    }

    async fn begin(&self, model: &ModelRef, request: ModelRequest) -> purr_kit::Result<()> {
        lock(&self.requests).push(request);
        lock(&self.models).push(model.clone());
        if let Some(entered) = lock(&self.entered).take() {
            let _ = entered.send(());
        }
        if let Some(gate) = &self.gate {
            gate.wait().await;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Generator for SequenceGenerator {
    async fn generate(
        &self,
        model: &ModelRef,
        request: ModelRequest,
    ) -> purr_kit::Result<GenerateResponse> {
        self.begin(model, request).await?;
        let mut responses = lock(&self.responses);
        if responses.len() > 1 {
            Ok(responses
                .pop_front()
                .unwrap_or_else(|| panic!("responses has at least two entries")))
        } else {
            Ok(responses
                .front()
                .cloned()
                .unwrap_or_else(|| panic!("the sequence generator must have a response")))
        }
    }

    async fn generate_stream(
        &self,
        _model: &ModelRef,
        _request: ModelRequest,
    ) -> purr_kit::Result<Box<dyn Stream>> {
        Err(purr_kit::Error::unsupported(
            "the sequence test generator uses the non-streaming fallback",
        ))
    }
}

fn runtime_with(generator: Arc<SequenceGenerator>) -> Runtime {
    Runtime::new(Provider::new(Arc::clone(&generator) as Arc<dyn Generator>))
}

fn scripted_runtime(text: &str) -> Runtime {
    let generator = expect_ok_label(
        ScriptedGenerator::with_text(DEFAULT_MODEL, text),
        "scripted generator",
    );
    Runtime::new(Provider::new(Arc::new(generator)))
}

fn empty_map() -> HostValue {
    HostValue::Map(std::collections::BTreeMap::new())
}

fn message_input(message: &str) -> HostValue {
    HostValue::map([("message".to_owned(), HostValue::String(message.to_owned()))])
}

fn run_command(
    runtime: &Runtime,
    instance: &AppInstanceId,
    command: &str,
    input: HostValue,
) -> HostValue {
    let outcome = expect_ok_label(
        block_on(runtime.run(instance, command, input)),
        "run app command",
    );
    outcome.value().clone()
}

fn chat_command(runtime: &Runtime, instance: &AppInstanceId, input: HostValue) -> HostValue {
    run_command(runtime, instance, "chat", input)
}

fn reject_code(reply: &HostValue) -> String {
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(false)), "{reply:?}");
    reply
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(HostValue::as_str)
        .unwrap_or_else(|| panic!("rejected reply must carry an error code: {reply:?}"))
        .to_owned()
}

fn wait_next_snapshot(
    runtime: &Runtime,
    instance: &AppInstanceId,
    previous_revision: u64,
) -> UiSnapshot {
    expect_ok_label(
        block_on(
            runtime
                .handle()
                .wait_ui_snapshot(instance, previous_revision),
        ),
        "wait for next ui snapshot",
    )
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

fn snapshot_texts_containing(snapshot: &UiSnapshot, needle: &str) -> Vec<String> {
    snapshot_texts(snapshot)
        .into_iter()
        .filter(|text| text.contains(needle))
        .collect()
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

fn text_by_key(snapshot: &UiSnapshot, key: &str) -> Option<String> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::Text { text, .. }) => Some(text.clone()),
            _ => None,
        })
}

fn action_token(snapshot: &UiSnapshot, key: &str) -> UiActionToken {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(
                UiNode::Button { action, .. }
                | UiNode::TextInput { action, .. }
                | UiNode::Select { action, .. }
                | UiNode::Checkbox { action, .. },
            ) => Some(*action),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the snapshot has no interactive node keyed `{key}`"))
}

fn text_input_value(snapshot: &UiSnapshot, key: &str) -> Option<String> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::TextInput { value, .. }) => Some(value.clone().unwrap_or_default()),
            _ => None,
        })
}

fn node_count(node: &UiNode) -> usize {
    let mut count = 1;
    if let UiNode::Column { children, .. }
    | UiNode::Row { children, .. }
    | UiNode::Panel { children, .. }
    | UiNode::Scroll { children, .. } = node
    {
        for child in children {
            count += node_count(child);
        }
    }
    count
}

fn snapshot_node_count(snapshot: &UiSnapshot) -> usize {
    snapshot
        .views()
        .iter()
        .map(|view| node_count(view.tree().root()))
        .sum()
}

fn dispatch_action_on(
    runtime: &Runtime,
    instance: &AppInstanceId,
    snapshot: &UiSnapshot,
    key: &str,
    values: HostValue,
) -> UiSnapshot {
    let request = UiActionRequest::new(action_token(snapshot, key), values);
    expect_ok_label(
        block_on(runtime.dispatch_ui_action(request)),
        "dispatch ui action",
    );
    expect_ok_label(runtime.ui_snapshot(instance), "snapshot after action")
}

fn compose_draft(
    runtime: &Runtime,
    instance: &AppInstanceId,
    snapshot: &UiSnapshot,
    draft: &str,
) -> UiSnapshot {
    dispatch_action_on(
        runtime,
        instance,
        snapshot,
        "composer-input",
        HostValue::map([("value".to_owned(), HostValue::String(draft.to_owned()))]),
    )
}

#[test]
fn chat_bundle_discovers_as_an_app_with_default_loop_and_renders_empty_bounded_view() {
    let runtime = scripted_runtime("unused");
    let instance = start_chat(&runtime, Vec::new());
    let snapshot = expect_ok_label(runtime.ui_snapshot(&instance), "initial chat snapshot");
    assert_eq!(snapshot.views().len(), 1);
    let view = &snapshot.views()[0];
    assert_eq!(view.contribution_id().as_str(), CHAT_VIEW_ID);
    assert_eq!(view.title(), Some("Chat"));
    assert_eq!(view.slot(), UiSlot::Main);
    assert!(snapshot_has_text(
        &snapshot,
        "No messages yet. Type a message and send it, or run the chat command."
    ));
    assert_eq!(
        text_by_key(&snapshot, "chat-status").as_deref(),
        Some("Status: Ready")
    );
    assert_eq!(
        text_by_key(&snapshot, "chat-pending").as_deref(),
        Some("Pending: none")
    );
    assert_eq!(
        text_input_value(&snapshot, "composer-input").as_deref(),
        Some("")
    );
    assert!(snapshot_has_text(&snapshot, "Send"));
    assert!(snapshot_has_text(&snapshot, "Clear chat"));
    let root = view.tree().root();
    match node_by_key(root, "transcript-scroll") {
        Some(UiNode::Scroll { label, .. }) => {
            assert_eq!(label.as_deref(), Some("Conversation transcript"));
        }
        other => panic!("the chat transcript must be a labeled scroll node: {other:?}"),
    }
    match node_by_key(root, "composer-panel") {
        Some(UiNode::Panel { label, .. }) => {
            assert_eq!(label.as_deref(), Some("Message composer"));
        }
        other => panic!("the chat composer must be a labeled panel: {other:?}"),
    }
    assert!(
        snapshot_node_count(&snapshot) < 64,
        "the empty chat view must stay minimal"
    );
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop chat app");
}

#[test]
fn chat_ui_compose_and_send_round_trip_appends_one_user_and_assistant_entry() {
    let runtime = scripted_runtime("hello from the model");
    let instance = start_chat(&runtime, Vec::new());
    let initial = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let initial_revision = initial.revision();

    let composed = compose_draft(&runtime, &instance, &initial, "hello chat");
    assert!(composed.revision() > initial_revision);
    assert_eq!(
        text_input_value(&composed, "composer-input").as_deref(),
        Some("hello chat")
    );
    assert_eq!(
        text_by_key(&composed, "chat-status").as_deref(),
        Some("Status: Ready")
    );

    let sent = dispatch_action_on(&runtime, &instance, &composed, "send-button", empty_map());
    assert!(sent.revision() > composed.revision());
    let texts = snapshot_texts(&sent);
    assert!(
        texts.iter().any(|text| text == "You: hello chat"),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text == "Assistant: hello from the model"),
        "{texts:?}"
    );
    assert_eq!(
        text_by_key(&sent, "chat-status").as_deref(),
        Some("Status: Completed")
    );
    assert_eq!(
        text_by_key(&sent, "chat-pending").as_deref(),
        Some("Pending: none")
    );
    assert_eq!(
        text_input_value(&sent, "composer-input").as_deref(),
        Some("")
    );
    assert!(!snapshot_has_text(
        &sent,
        "No messages yet. Type a message and send it, or run the chat command."
    ));
    let user_entries = snapshot_texts_containing(&sent, "You: hello chat");
    let assistant_entries = snapshot_texts_containing(&sent, "Assistant: hello from the model");
    assert_eq!(user_entries.len(), 1, "the user entry must not duplicate");
    assert_eq!(
        assistant_entries.len(),
        1,
        "the assistant entry must not duplicate"
    );
    assert!(
        node_by_key(sent.views()[0].tree().root(), "entry-1").is_some(),
        "the first transcript entry uses its deterministic sequence key"
    );
    assert!(
        node_by_key(sent.views()[0].tree().root(), "entry-2").is_some(),
        "the second transcript entry uses its deterministic sequence key"
    );

    // The action tokens of the earlier snapshot revision are stale.
    let stale = UiActionRequest::new(action_token(&composed, "send-button"), empty_map());
    let error = expect_err(block_on(runtime.dispatch_ui_action(stale)), "stale action");
    assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop chat app");
}

#[test]
fn chat_rejects_empty_oversized_malformed_and_non_never_approval_inputs_without_losing_state() {
    let runtime = Runtime::without_provider();
    let instance = start_chat(&runtime, Vec::new());
    let initial = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let composed = compose_draft(&runtime, &instance, &initial, "keep this draft");
    let draft_revision = composed.revision();

    let oversized = "x".repeat(MAX_MESSAGE_BYTES + 1);
    let oversized_model = "m".repeat(257);
    let oversized_system = "s".repeat(8193);
    let cases: Vec<(&str, HostValue, &str)> = vec![
        ("empty message", message_input(""), "CHAT_EMPTY_MESSAGE"),
        (
            "whitespace message",
            message_input("   "),
            "CHAT_EMPTY_MESSAGE",
        ),
        (
            "oversized message",
            message_input(&oversized),
            "CHAT_MESSAGE_TOO_LARGE",
        ),
        (
            "non-string message",
            HostValue::map([("message".to_owned(), HostValue::Integer(7))]),
            "CHAT_INVALID_REQUEST",
        ),
        (
            "unknown field",
            HostValue::map([
                ("message".to_owned(), HostValue::String("hi".to_owned())),
                ("extra".to_owned(), HostValue::Bool(true)),
            ]),
            "CHAT_INVALID_REQUEST",
        ),
        (
            "ambiguous message and input",
            HostValue::map([
                ("message".to_owned(), HostValue::String("hi".to_owned())),
                ("input".to_owned(), HostValue::String("also hi".to_owned())),
            ]),
            "CHAT_INVALID_REQUEST",
        ),
        ("missing message", empty_map(), "CHAT_INVALID_REQUEST"),
        (
            "non-table command input",
            HostValue::String("hi".to_owned()),
            "CHAT_INVALID_REQUEST",
        ),
        (
            "oversized model",
            HostValue::map([
                ("message".to_owned(), HostValue::String("hi".to_owned())),
                ("model".to_owned(), HostValue::String(oversized_model)),
            ]),
            "CHAT_MODEL_TOO_LARGE",
        ),
        (
            "oversized system",
            HostValue::map([
                ("message".to_owned(), HostValue::String("hi".to_owned())),
                ("system".to_owned(), HostValue::String(oversized_system)),
            ]),
            "CHAT_SYSTEM_TOO_LARGE",
        ),
        (
            "non-never approval",
            HostValue::map([
                ("message".to_owned(), HostValue::String("hi".to_owned())),
                (
                    "approval".to_owned(),
                    HostValue::String("always".to_owned()),
                ),
            ]),
            "CHAT_APPROVAL_UNSUPPORTED",
        ),
        (
            "malformed policy",
            HostValue::map([
                ("message".to_owned(), HostValue::String("hi".to_owned())),
                (
                    "policy".to_owned(),
                    HostValue::map([("max_turns".to_owned(), HostValue::Integer(0))]),
                ),
            ]),
            "LOOP_INVALID_REQUEST",
        ),
    ];
    let mut revision = draft_revision;
    for (label, input, expected_code) in cases {
        let reply = chat_command(&runtime, &instance, input);
        assert_eq!(
            reject_code(&reply),
            expected_code,
            "{label}: the rejection must preserve the stable code"
        );
        let snapshot = wait_next_snapshot(&runtime, &instance, revision);
        assert!(
            snapshot.revision() > revision,
            "{label}: status update must re-render"
        );
        revision = snapshot.revision();
        assert!(
            text_by_key(&snapshot, "chat-status")
                .unwrap_or_default()
                .contains(expected_code),
            "{label}: the bounded status must surface the error code"
        );
        assert_eq!(
            text_input_value(&snapshot, "composer-input").as_deref(),
            Some("keep this draft"),
            "{label}: rejected input must not lose the composed draft"
        );
        assert!(
            !snapshot_texts_containing(&snapshot, "You: ")
                .iter()
                .any(|text| text.starts_with("You: hi")),
            "{label}: rejected input must not append transcript entries"
        );
        assert!(
            snapshot_has_text(
                &snapshot,
                "No messages yet. Type a message and send it, or run the chat command."
            ),
            "{label}: the empty transcript state must stay visible"
        );
    }

    // The transcript must still be empty after every rejection.
    let empty_snapshot = expect_ok_label(runtime.ui_snapshot(&instance), "snapshot after rejects");
    assert!(snapshot_has_text(
        &empty_snapshot,
        "No messages yet. Type a message and send it, or run the chat command."
    ));
    assert_eq!(
        text_input_value(&empty_snapshot, "composer-input").as_deref(),
        Some("keep this draft")
    );

    // A compose action with an oversized value keeps the previous draft.
    let after_bad_compose = dispatch_action_on(
        &runtime,
        &instance,
        &empty_snapshot,
        "composer-input",
        HostValue::map([("value".to_owned(), HostValue::String(oversized))]),
    );
    assert_eq!(
        text_input_value(&after_bad_compose, "composer-input").as_deref(),
        Some("keep this draft")
    );
    assert!(text_by_key(&after_bad_compose, "chat-status")
        .unwrap_or_default()
        .contains("CHAT_MESSAGE_TOO_LARGE"));

    // A null chat input consumes the composed draft only when it is valid;
    // an empty draft is rejected with CHAT_EMPTY_MESSAGE and no state loss.
    let cleared = dispatch_action_on(
        &runtime,
        &instance,
        &after_bad_compose,
        "clear-button",
        empty_map(),
    );
    assert_eq!(
        text_input_value(&cleared, "composer-input").as_deref(),
        Some("")
    );
    let revision = cleared.revision();
    let reply = chat_command(&runtime, &instance, HostValue::Null);
    assert_eq!(reject_code(&reply), "CHAT_EMPTY_MESSAGE");
    let snapshot = wait_next_snapshot(&runtime, &instance, revision);
    assert!(snapshot_has_text(
        &snapshot,
        "No messages yet. Type a message and send it, or run the chat command."
    ));
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop chat app");
}

#[test]
fn chat_model_and_tool_errors_become_bounded_status_and_keep_transcript_consistent() {
    // Provider-less model failure becomes a bounded status and preserves the
    // accepted user entry without inventing an assistant answer.
    let runtime = Runtime::without_provider();
    let instance = start_chat(&runtime, Vec::new());
    let before = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let reply = chat_command(&runtime, &instance, message_input("hello without model"));
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(false)));
    assert_eq!(reject_code(&reply), "LOOP_MODEL_FAILED");
    let snapshot = wait_next_snapshot(&runtime, &instance, before.revision());
    let status = text_by_key(&snapshot, "chat-status").unwrap_or_default();
    assert!(status.contains("LOOP_MODEL_FAILED"), "{status}");
    let texts = snapshot_texts(&snapshot);
    assert!(texts.iter().any(|text| text == "You: hello without model"));
    assert!(
        !texts.iter().any(|text| text.starts_with("Assistant:")),
        "a failed model call must not append an assistant entry: {texts:?}"
    );
    expect_ok_label(
        block_on(runtime.stop_app(&instance)),
        "stop model failure app",
    );

    // A missing tool grant is reported to the model as a bounded tool result;
    // the loop recovers and the transcript shows the tool error and answer.
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response("calling missing", &[("call_1", "missing", "{}")]),
            text_response("recovered after tool error"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let instance = start_chat(&runtime, Vec::new());
    let before = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let reply = chat_command(&runtime, &instance, message_input("use a missing tool"));
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
    let snapshot = wait_next_snapshot(&runtime, &instance, before.revision());
    assert_eq!(
        text_by_key(&snapshot, "chat-status").as_deref(),
        Some("Status: Completed")
    );
    let tool_entries = snapshot_texts_containing(&snapshot, "Tool: ");
    assert_eq!(tool_entries.len(), 1, "{tool_entries:?}");
    assert!(
        tool_entries[0].contains("TOOL_NOT_FOUND")
            || tool_entries[0].contains("CAPABILITY")
            || tool_entries[0].contains("TOOL_DENIED"),
        "the tool guard failure must stay model-facing: {tool_entries:?}"
    );
    let texts = snapshot_texts(&snapshot);
    assert!(texts.iter().any(|text| text == "You: use a missing tool"));
    assert!(texts
        .iter()
        .any(|text| text == "Assistant: recovered after tool error"));
    assert_eq!(
        snapshot_texts_containing(&snapshot, "You: use a missing tool").len(),
        1
    );
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop tool error app");
}

#[test]
fn chat_tool_call_turn_appends_tool_results_and_passes_bounded_history_to_the_next_turn() {
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response(
                "calling echo",
                &[("call_1", "echo", "{\"text\":\"from model\"}")],
            ),
            text_response("tool finished"),
            text_response("second turn answer"),
        ],
        None,
        None,
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let instance = start_chat(&runtime, vec![echo_tool_plugin()]);
    grant_tool_call(&runtime, &instance, LOOP_ID);
    let before = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let reply = chat_command(&runtime, &instance, message_input("use the echo tool"));
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
    let snapshot = wait_next_snapshot(&runtime, &instance, before.revision());
    let texts = snapshot_texts(&snapshot);
    assert!(texts.iter().any(|text| text == "You: use the echo tool"));
    assert!(
        texts
            .iter()
            .any(|text| text.starts_with("Assistant: calling echo")),
        "{texts:?}"
    );
    let tool_entries = snapshot_texts_containing(&snapshot, "Tool: echo: ");
    assert_eq!(tool_entries.len(), 1, "{tool_entries:?}");
    assert!(
        tool_entries[0].contains("from model"),
        "the tool result payload must be visible: {tool_entries:?}"
    );
    assert!(texts.iter().any(|text| text == "Assistant: tool finished"));
    assert_eq!(
        snapshot_texts_containing(&snapshot, "You: use the echo tool").len(),
        1,
        "the user entry must not duplicate across assistant and tool entries"
    );
    assert_eq!(
        snapshot_texts_containing(&snapshot, "Assistant: tool finished").len(),
        1
    );
    let requests = generator.requests();
    assert_eq!(requests.len(), 2);
    let second_prompt = requests[1]
        .messages
        .last()
        .unwrap_or_else(|| panic!("the second request carries a prompt"))
        .content
        .as_text();
    assert!(
        second_prompt.contains("echoed") && second_prompt.contains("from model"),
        "the tool result must be fed back to the model: {second_prompt}"
    );

    // The next turn carries bounded previous user/assistant history in the
    // app-owned system prompt without resending tool entries verbatim.
    let before_second = expect_ok_label(runtime.ui_snapshot(&instance), "second snapshot");
    let reply = chat_command(&runtime, &instance, message_input("follow up"));
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
    let snapshot = wait_next_snapshot(&runtime, &instance, before_second.revision());
    let texts = snapshot_texts(&snapshot);
    assert!(texts.iter().any(|text| text == "You: follow up"));
    assert!(texts
        .iter()
        .any(|text| text == "Assistant: second turn answer"));
    assert_eq!(
        snapshot_texts_containing(&snapshot, "You: use the echo tool").len(),
        1,
        "earlier transcript entries must not be duplicated by the next turn"
    );
    assert_eq!(
        snapshot_texts_containing(&snapshot, "Assistant: tool finished").len(),
        1
    );
    let requests = generator.requests();
    assert_eq!(requests.len(), 3);
    let third_system = requests[2]
        .messages
        .first()
        .filter(|message| message.role == Role::System)
        .map(|message| message.content.as_text())
        .unwrap_or_default();
    assert!(
        third_system.contains("Conversation so far:") && third_system.contains("tool finished"),
        "bounded app-owned history must be passed to the next model request: {third_system}"
    );
    assert!(
        !third_system.contains("from model"),
        "tool result entries stay out of the bounded prompt history: {third_system}"
    );
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop tool call app");
}

#[test]
fn chat_run_streams_model_chunks_and_completes_a_chat_turn_through_the_run_stream() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = expect_ok_label(
        ScriptedGenerator::with_text(DEFAULT_MODEL, "streamed answer"),
        "scripted generator",
    )
    .with_gate(gate.clone())
    .with_entry_signal(entered_tx);
    let runtime = Runtime::new(Provider::new(Arc::new(generator)));
    let instance = start_chat(&runtime, Vec::new());
    let before = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let handle = expect_ok_label(
        runtime.start_run(&instance, "chat", message_input("stream this")),
        "start chat run",
    );
    let run_id = handle.id().clone();
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the scripted provider was not entered: {error}"),
    }
    let mut live = expect_ok_label(
        runtime.subscribe_run_events(&run_id, RunEventSequence::FIRST),
        "subscribe run events",
    );
    gate.open();
    let outcome = expect_ok_label(block_on(handle.wait()), "wait chat run");
    assert_eq!(
        outcome.value().get("ok"),
        Some(&HostValue::Bool(true)),
        "{:?}",
        outcome.value()
    );
    let mut labels = Vec::new();
    let mut kinds = Vec::new();
    loop {
        match block_on(live.next_event()) {
            RunEventStreamOutcome::Event(event) => {
                kinds.push(event.kind().clone());
                match event.kind() {
                    RunEventKind::StreamChunk(chunk) => labels.push(chunk.stream().to_owned()),
                    RunEventKind::State(state) => labels.push(format!("state:{}", state.as_str())),
                    RunEventKind::ToolProgress(progress) => {
                        labels.push(format!("tool:{}", progress.tool()));
                    }
                }
            }
            RunEventStreamOutcome::Lagged { .. } => panic!("the test subscriber must not lag"),
            RunEventStreamOutcome::Closed => break,
        }
    }
    assert!(
        labels.iter().any(|label| label == "state:running"),
        "{labels:?}"
    );
    assert_eq!(
        labels
            .iter()
            .filter(|label| label.as_str() == "start"
                || label.as_str() == "text"
                || label.as_str() == "end")
            .count(),
        3,
        "streaming model chunks must be published on the active chat run: {labels:?}"
    );
    assert!(labels.iter().any(|label| label == "end"), "{labels:?}");
    assert!(
        labels.iter().any(|label| label == "state:completed"),
        "{labels:?}"
    );
    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, RunEventKind::StreamChunk(_))),
        "the model stream must emit StreamChunk run events"
    );
    let snapshot = wait_next_snapshot(&runtime, &instance, before.revision());
    let texts = snapshot_texts(&snapshot);
    assert!(texts.iter().any(|text| text == "You: stream this"));
    assert!(texts
        .iter()
        .any(|text| text == "Assistant: streamed answer"));
    assert_eq!(
        text_by_key(&snapshot, "chat-status").as_deref(),
        Some("Status: Completed")
    );
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop stream app");
}

#[test]
fn chat_run_consumes_steer_input_at_the_next_turn_boundary_and_appends_it() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = Arc::new(SequenceGenerator::new(
        [
            tool_call_response(
                "calling echo",
                &[("call_1", "echo", "{\"text\":\"first\"}")],
            ),
            text_response("steered answer"),
        ],
        Some(gate.clone()),
        Some(entered_tx),
    ));
    let runtime = runtime_with(Arc::clone(&generator));
    let instance = start_chat(&runtime, vec![echo_tool_plugin()]);
    grant_tool_call(&runtime, &instance, LOOP_ID);
    let before = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let handle = expect_ok_label(
        runtime.start_run(&instance, "chat", message_input("start chat")),
        "start steered chat run",
    );
    let run_id = handle.id().clone();
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the generator was not entered: {error}"),
    }
    let _receipt = expect_ok_label(
        runtime.steer_run(RunSteerRequest::new(
            run_id.clone(),
            HostValue::String("focus on tests".to_owned()),
        )),
        "queue steer input",
    );
    gate.open();
    let outcome = expect_ok_label(block_on(handle.wait()), "wait steered chat run");
    assert_eq!(
        outcome.value().get("ok"),
        Some(&HostValue::Bool(true)),
        "{:?}",
        outcome.value()
    );
    let requests = generator.requests();
    assert_eq!(requests.len(), 2);
    let second_prompt = requests[1]
        .messages
        .last()
        .unwrap_or_else(|| panic!("second request prompt"))
        .content
        .as_text();
    assert!(
        second_prompt.contains("user: focus on tests"),
        "the steer input must be consumed before the next model turn: {second_prompt}"
    );
    let snapshot = wait_next_snapshot(&runtime, &instance, before.revision());
    let texts = snapshot_texts(&snapshot);
    assert!(texts.iter().any(|text| text == "You: start chat"));
    assert!(texts.iter().any(|text| text == "You: focus on tests"));
    assert!(texts.iter().any(|text| text == "Assistant: steered answer"));
    assert_eq!(
        snapshot_texts_containing(&snapshot, "You: focus on tests").len(),
        1,
        "the steer entry must appear exactly once"
    );
    assert_eq!(
        text_by_key(&snapshot, "chat-status").as_deref(),
        Some("Status: Completed")
    );
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop steered app");
}

#[test]
fn chat_cancel_during_gated_model_marks_status_cancelled_without_false_assistant() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = expect_ok_label(
        ScriptedGenerator::with_text(DEFAULT_MODEL, "late answer"),
        "scripted generator",
    )
    .with_gate(gate.clone())
    .with_entry_signal(entered_tx);
    let runtime = Runtime::new(Provider::new(Arc::new(generator)));
    let instance = start_chat(&runtime, Vec::new());
    let before = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let handle = expect_ok_label(
        runtime.start_run(&instance, "chat", message_input("cancel this")),
        "start cancellable chat run",
    );
    let run_id = handle.id().clone();
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the scripted provider was not entered: {error}"),
    }
    assert!(
        runtime.cancel_run(&run_id),
        "the active run must be cancellable"
    );
    gate.open();
    let error = expect_err(block_on(handle.wait()), "cancelled chat run");
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert!(!runtime.is_run_active(&run_id));
    let snapshot = wait_next_snapshot(&runtime, &instance, before.revision());
    assert_eq!(
        text_by_key(&snapshot, "chat-status").as_deref(),
        Some("Status: Cancelled")
    );
    assert_eq!(
        text_by_key(&snapshot, "chat-pending").as_deref(),
        Some("Pending: none")
    );
    let texts = snapshot_texts(&snapshot);
    assert!(texts.iter().any(|text| text == "You: cancel this"));
    assert!(
        !texts.iter().any(|text| text.contains("late answer")),
        "a cancelled turn must not append a false assistant answer: {texts:?}"
    );
    assert!(!texts.iter().any(|text| text.starts_with("Assistant:")));
    assert_eq!(
        snapshot_texts_containing(&snapshot, "You: cancel this").len(),
        1
    );
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop cancelled app");
}

#[test]
fn chat_transcript_bounds_clear_and_instance_isolation_hold() {
    let runtime = scripted_runtime("bounded reply");
    let instance = start_chat(&runtime, Vec::new());
    let mut revision =
        expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot").revision();

    // 20 turns append 40 entries, exceeding the 32-entry transcript bound.
    for turn in 1..=20 {
        let input = message_input(&format!("turn {turn}"));
        let reply = chat_command(&runtime, &instance, input);
        assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
        let snapshot = wait_next_snapshot(&runtime, &instance, revision);
        revision = snapshot.revision();
    }
    let snapshot = expect_ok_label(runtime.ui_snapshot(&instance), "bounded snapshot");
    let history = run_command(&runtime, &instance, "history", HostValue::Null);
    assert_eq!(
        history.get("ok"),
        Some(&HostValue::Bool(true)),
        "{history:?}"
    );
    assert_eq!(
        history.get("count").and_then(HostValue::as_i64),
        Some(MAX_TRANSCRIPT_ENTRIES as i64)
    );
    assert!(
        history
            .get("trimmed")
            .and_then(HostValue::as_i64)
            .unwrap_or(0)
            >= 8,
        "oldest entries must be trimmed: {history:?}"
    );
    let entries = history
        .get("entries")
        .and_then(HostValue::as_array)
        .unwrap_or_else(|| panic!("history entries must be an array: {history:?}"));
    assert_eq!(entries.len(), MAX_TRANSCRIPT_ENTRIES);
    let first_kept = entries[0]
        .get("seq")
        .and_then(HostValue::as_i64)
        .unwrap_or(0);
    assert!(
        first_kept >= 9,
        "the oldest entries must be dropped first: {history:?}"
    );
    let user_texts = snapshot_texts_containing(&snapshot, "You: ");
    assert_eq!(user_texts.len(), MAX_TRANSCRIPT_ENTRIES / 2);
    assert!(snapshot_node_count(&snapshot) < 256);
    assert!(
        !snapshot_texts(&snapshot)
            .iter()
            .any(|text| text == "You: turn 1"),
        "trimmed entries must leave the snapshot"
    );
    assert!(snapshot_texts(&snapshot)
        .iter()
        .any(|text| text == "You: turn 20"));

    // Clear command resets transcript, draft and status and re-renders.
    let revision_before_clear = snapshot.revision();
    let cleared = run_command(&runtime, &instance, "clear", HostValue::Null);
    assert_eq!(
        cleared.get("ok"),
        Some(&HostValue::Bool(true)),
        "{cleared:?}"
    );
    let snapshot = wait_next_snapshot(&runtime, &instance, revision_before_clear);
    assert!(snapshot_has_text(
        &snapshot,
        "No messages yet. Type a message and send it, or run the chat command."
    ));
    assert_eq!(
        text_by_key(&snapshot, "chat-status").as_deref(),
        Some("Status: Ready")
    );
    assert_eq!(
        text_input_value(&snapshot, "composer-input").as_deref(),
        Some("")
    );
    let cleared_history = run_command(&runtime, &instance, "history", HostValue::Null);
    assert_eq!(
        cleared_history.get("count").and_then(HostValue::as_i64),
        Some(0)
    );
    match cleared_history.get("entries") {
        Some(HostValue::Array(entries)) => assert!(entries.is_empty()),
        Some(HostValue::Map(entries)) => assert!(entries.is_empty()),
        other => panic!("cleared history entries must be an empty sequence: {other:?}"),
    }

    // The clear button action resets composed draft and transcript too.
    let composed = compose_draft(&runtime, &instance, &snapshot, "draft to clear");
    assert_eq!(
        text_input_value(&composed, "composer-input").as_deref(),
        Some("draft to clear")
    );
    let cleared_action =
        dispatch_action_on(&runtime, &instance, &composed, "clear-button", empty_map());
    assert_eq!(
        text_input_value(&cleared_action, "composer-input").as_deref(),
        Some("")
    );
    assert!(snapshot_has_text(
        &cleared_action,
        "No messages yet. Type a message and send it, or run the chat command."
    ));

    // A second instance starts with isolated transcript, draft and status.
    let other = start_chat(&runtime, Vec::new());
    let other_snapshot = expect_ok_label(runtime.ui_snapshot(&other), "other snapshot");
    assert!(snapshot_has_text(
        &other_snapshot,
        "No messages yet. Type a message and send it, or run the chat command."
    ));
    let other_revision = other_snapshot.revision();
    let reply = chat_command(&runtime, &other, message_input("isolated turn"));
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
    let other_snapshot = wait_next_snapshot(&runtime, &other, other_revision);
    assert!(other_snapshot
        .views()
        .iter()
        .any(|view| node_by_key(view.tree().root(), "entry-1").is_some()));

    // Stop cleanup removes the instance UI and commands; the other instance
    // keeps its state.
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop first chat app");
    let error = expect_err(runtime.ui_snapshot(&instance), "stopped snapshot");
    assert_eq!(error.code(), RuntimeErrorCode::InstanceNotFound);
    let error = expect_err(
        block_on(runtime.run(&instance, "history", HostValue::Null)),
        "command after stop",
    );
    assert_eq!(error.code(), RuntimeErrorCode::InstanceNotFound);
    let still_other = expect_ok_label(runtime.ui_snapshot(&other), "other snapshot after stop");
    assert!(snapshot_texts(&still_other)
        .iter()
        .any(|text| text == "You: isolated turn"));
    expect_ok_label(block_on(runtime.stop_app(&other)), "stop other chat app");
}
