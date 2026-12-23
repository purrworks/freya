//! Integration tests for the built-in `freya.automation` reference Lua app.
//!
//! These tests discover the real repository `bundles/automation` app, assemble
//! its independent bundle and drive the app through its semantic `ui/v1`
//! actions and app commands with a real `Runtime`. They assert independent
//! bundle assembly without private plugins or model providers, bounded UI
//! structure across every supported semantic control, deterministic job
//! operations and failure reporting, input rejection without state loss,
//! bounded tracked history, host job capacity and cancellation, isolated app
//! instances and stop cleanup of jobs, views and commands.

mod common;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use freya_capabilities::ScriptedGenerator;
use freya_runtime::{
    discover_packages, AppInstanceId, HostValue, JobFailure, JobId, JobSpec, JobState, LuaPackage,
    PackageId, PackageKind, PackageSource, Runtime, RuntimeErrorCode, UiActionRequest,
    UiActionToken, UiNode, UiSlot, UiSnapshot,
};
use purr_kit::inference::Provider;

use common::block_on;

const AUTOMATION_ID: &str = "freya.automation";
const AUTOMATION_VIEW_ID: &str = "automation.main";
const AUTOMATION_TITLE: &str = "Freya Automation";
const EMPTY_JOBS_TEXT: &str = "No jobs yet. Submit a job to run it in the background.";
const EMPTY_FILTERED_TEXT: &str = "No active jobs match the current filter.";
const MAX_INPUT_BYTES: usize = 2048;
const MAX_JOBS: usize = 16;
const WAITER_DROP_APP_ID: &str = "freya.test.waiter-drop";
const WAITER_DROP_SOURCE: &str = r#"
local state = { job_id = nil, dropped = false, resumed = false, error = "" }

freya.ui.view("waiter.main", { slot = "main", title = "Waiter" }, function()
    return {
        type = "text",
        key = "waiter-root",
        text = state.resumed and "resumed" or "waiting",
    }
end)

freya.context.register_service("waiter.test.state", function()
    return {
        job_id = state.job_id or "",
        resumed = state.resumed,
        dropped = state.dropped,
        error = state.error,
    }
end)

freya.app.command("start_waiter", function()
    local receipt = freya.jobs.submit({
        label = "waiter-drop-job",
        run = function()
            return { ok = true }
        end,
    })
    state.job_id = receipt.job_id
    state.resumed = false
    state.dropped = false
    state.error = ""
    freya.async.spawn(function()
        local _ok, record = pcall(function()
            return freya.jobs.wait(receipt.job_id)
        end)
        state.resumed = true
        state.error = tostring(record)
        if state.dropped then
            return
        end
        pcall(function()
            freya.ui.invalidate("waiter.main")
        end)
    end)
    return { job_id = receipt.job_id }
end)

freya.app.command("drop_and_cancel", function()
    if state.job_id ~= nil then
        pcall(function()
            freya.jobs.cancel(state.job_id)
        end)
    end
    state.dropped = true
    return { dropped = true }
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

fn package_id(value: &str) -> PackageId {
    expect_ok_label(PackageId::new(value), "valid package id")
}

fn automation_launch_packages() -> (LuaPackage, Vec<LuaPackage>) {
    let discovered = expect_ok_label(
        discover_packages(&[bundles_root()]),
        "discover repository bundles",
    );
    let package = discovered
        .get(&package_id(AUTOMATION_ID))
        .unwrap_or_else(|| panic!("the built-in {AUTOMATION_ID} package must be discovered"));
    assert_eq!(package.kind(), PackageKind::App);
    assert_eq!(package.launcher_title(), AUTOMATION_TITLE);
    let manifest = package.manifest();
    let ui = manifest
        .ui()
        .unwrap_or_else(|| panic!("the automation app manifest must declare ui/v1"));
    assert_eq!(ui.protocol_version().as_str(), "ui/v1");
    assert!(ui.declares_slot(UiSlot::Main));
    assert!(
        manifest.requires().is_empty(),
        "the automation app must not require a private plugin"
    );
    assert!(manifest.provides().is_empty());
    assert!(
        manifest.capabilities().is_empty(),
        "the automation app requests no host capability"
    );
    for command in ["submit", "cancel", "refresh", "list", "clear"] {
        assert!(
            manifest
                .declarations()
                .commands()
                .iter()
                .any(|declared| declared.name() == command),
            "the automation manifest must declare command `{command}`"
        );
    }
    let bundle = expect_ok_label(
        discovered.assemble_bundle(&package_id(AUTOMATION_ID)),
        "assemble automation bundle",
    );
    assert_eq!(bundle.app_id().as_str(), AUTOMATION_ID);
    assert_eq!(bundle.launcher_title(), AUTOMATION_TITLE);
    assert!(
        bundle.plugins().is_empty(),
        "the automation bundle must assemble independently without private plugins"
    );
    bundle.launch_packages()
}

fn start_automation(runtime: &Runtime) -> AppInstanceId {
    let (app, plugins) = automation_launch_packages();
    assert!(plugins.is_empty());
    expect_ok_label(
        block_on(runtime.start_app(app, plugins)),
        "start automation app",
    )
}

fn scripted_provider() -> Provider {
    let generator = expect_ok_label(
        ScriptedGenerator::with_text("scripted/model", "unused"),
        "scripted generator",
    );
    Provider::new(Arc::new(generator))
}

fn runtime_with_job_limits(capacity: usize, concurrency: usize) -> Runtime {
    expect_ok_label(
        Runtime::with_job_limits(scripted_provider(), capacity, concurrency),
        "Runtime::with_job_limits",
    )
}

fn empty_map() -> HostValue {
    HostValue::Map(std::collections::BTreeMap::new())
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

fn reject_code(reply: &HostValue) -> String {
    assert_eq!(reply.get("ok"), Some(&HostValue::Bool(false)), "{reply:?}");
    reply
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(HostValue::as_str)
        .unwrap_or_else(|| panic!("rejected reply must carry an error code: {reply:?}"))
        .to_owned()
}

fn string_field(value: &HostValue, key: &str) -> String {
    match value.get(key) {
        Some(HostValue::String(text)) => text.clone(),
        other => panic!("expected string field `{key}`, got {other:?}"),
    }
}

fn integer_field(value: &HostValue, key: &str) -> i64 {
    match value.get(key) {
        Some(HostValue::Integer(number)) => *number,
        other => panic!("expected integer field `{key}`, got {other:?}"),
    }
}

fn job_id_from_reply(reply: &HostValue) -> JobId {
    let text = string_field(reply, "job_id");
    let digits = text
        .strip_prefix("job:")
        .unwrap_or_else(|| panic!("job id `{text}` is not prefixed"));
    let sequence: u64 = digits
        .parse()
        .unwrap_or_else(|error| panic!("job id `{text}` is not numeric: {error}"));
    match JobId::new(sequence) {
        Some(id) => id,
        None => panic!("job id `{text}` must be non-zero"),
    }
}

fn submit_input(input: &str) -> HostValue {
    HostValue::map([("input".to_owned(), HostValue::String(input.to_owned()))])
}

fn submit_input_operation(input: &str, operation: &str) -> HostValue {
    HostValue::map([
        ("input".to_owned(), HostValue::String(input.to_owned())),
        (
            "operation".to_owned(),
            HostValue::String(operation.to_owned()),
        ),
    ])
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

fn select_value(snapshot: &UiSnapshot, key: &str) -> Option<String> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::Select { selected, .. }) => selected.clone(),
            _ => None,
        })
}

fn select_options(snapshot: &UiSnapshot, key: &str) -> Vec<(String, String)> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::Select { options, .. }) => Some(
                options
                    .iter()
                    .map(|option| (option.value.clone(), option.label.clone()))
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the snapshot has no select node keyed `{key}`"))
}

fn checkbox_checked(snapshot: &UiSnapshot, key: &str) -> Option<bool> {
    snapshot
        .views()
        .iter()
        .find_map(|view| match node_by_key(view.tree().root(), key) {
            Some(UiNode::Checkbox { checked, .. }) => Some(*checked),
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

fn compose_input(
    runtime: &Runtime,
    instance: &AppInstanceId,
    snapshot: &UiSnapshot,
    value: &str,
) -> UiSnapshot {
    dispatch_action_on(
        runtime,
        instance,
        snapshot,
        "task-input",
        HostValue::map([("value".to_owned(), HostValue::String(value.to_owned()))]),
    )
}

fn wait_for_snapshot(
    runtime: &Runtime,
    instance: &AppInstanceId,
    label: &str,
    mut ready: impl FnMut(&UiSnapshot) -> bool,
) -> UiSnapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = expect_ok_label(runtime.ui_snapshot(instance), "poll snapshot");
        if ready(&snapshot) {
            return snapshot;
        }
        if Instant::now() >= deadline {
            panic!(
                "{label}: timed out; snapshot texts: {:?}",
                snapshot_texts(&snapshot)
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_command_status(
    runtime: &Runtime,
    instance: &AppInstanceId,
    previous_revision: u64,
    expected: &str,
) -> UiSnapshot {
    wait_for_snapshot(runtime, instance, expected, |snapshot| {
        snapshot.revision() > previous_revision
            && text_by_key(snapshot, "automation-status")
                .unwrap_or_default()
                .contains(expected)
    })
}

fn snapshot_revision(runtime: &Runtime, instance: &AppInstanceId) -> u64 {
    expect_ok_label(runtime.ui_snapshot(instance), "read snapshot revision").revision()
}

fn wait_until_host_job_running(runtime: &Runtime, job_id: JobId, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match runtime.job(&job_id) {
            Ok(record) if record.state() == JobState::Running => return,
            Ok(_) => {}
            Err(error) => panic!("{label}: job lookup failed: {error}"),
        }
        if Instant::now() >= deadline {
            panic!("{label}: the host job never entered Running");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn pending_host_job(
    runtime: &Runtime,
    instance: &AppInstanceId,
    label: &str,
) -> freya_runtime::JobHandle {
    let spec = match JobSpec::new(label, HostValue::Null) {
        Ok(spec) => spec,
        Err(error) => panic!("test spec: {error}"),
    };
    let handle = expect_ok_label(
        runtime.submit_job(instance, AUTOMATION_ID, spec, move |_context, _input| {
            Box::pin(std::future::pending::<Result<HostValue, JobFailure>>())
        }),
        "submit pending host job",
    );
    wait_until_host_job_running(runtime, handle.job_id(), label);
    handle
}

fn cancel_host_job(runtime: &Runtime, job_id: JobId) {
    assert_eq!(
        runtime.cancel_job(&job_id),
        Ok(true),
        "the test host job must be cancelable"
    );
    let error = expect_err(block_on(runtime.wait_job(&job_id)), "cancel host job wait");
    assert_eq!(error.code(), RuntimeErrorCode::JobCancelled);
}

fn wait_for_waiter_resumed(runtime: &Runtime, instance: &AppInstanceId) -> HostValue {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let state = expect_ok_label(
            block_on(runtime.call_service(instance, "waiter.test.state", HostValue::Null)),
            "read waiter state service",
        );
        if state.get("resumed") == Some(&HostValue::Bool(true)) {
            return state;
        }
        if Instant::now() >= deadline {
            panic!("the cleared job waiter never resumed through its host continuation");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn automation_bundle_discovers_as_independent_app_and_renders_bounded_form() {
    let runtime = Runtime::without_provider();
    let instance = start_automation(&runtime);
    let snapshot = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    assert_eq!(snapshot.views().len(), 1);
    let view = &snapshot.views()[0];
    assert_eq!(view.contribution_id().as_str(), AUTOMATION_VIEW_ID);
    assert_eq!(view.title(), Some("Automation"));
    assert_eq!(view.slot(), UiSlot::Main);
    assert!(snapshot_has_text(&snapshot, EMPTY_JOBS_TEXT));
    assert_eq!(
        text_by_key(&snapshot, "automation-status").as_deref(),
        Some("Status: Ready")
    );
    assert_eq!(
        text_by_key(&snapshot, "automation-summary").as_deref(),
        Some("Jobs: 0 tracked, 0 active, 0 finished")
    );
    assert_eq!(
        text_by_key(&snapshot, "automation-filter").as_deref(),
        Some("Showing all jobs")
    );
    assert_eq!(
        text_input_value(&snapshot, "task-input").as_deref(),
        Some("")
    );
    assert_eq!(
        select_value(&snapshot, "operation-select").as_deref(),
        Some("checksum")
    );
    assert_eq!(
        select_options(&snapshot, "operation-select"),
        vec![
            ("checksum".to_owned(), "Checksum".to_owned()),
            ("words".to_owned(), "Word count".to_owned()),
            ("pairs".to_owned(), "Parse key=value pairs".to_owned()),
        ]
    );
    assert_eq!(checkbox_checked(&snapshot, "hide-finished"), Some(false));
    assert_eq!(select_options(&snapshot, "job-select"), Vec::new());
    assert_eq!(select_value(&snapshot, "job-select"), None);
    assert!(snapshot_has_text(&snapshot, "Submit job"));
    assert!(snapshot_has_text(&snapshot, "Cancel selected"));
    assert!(snapshot_has_text(&snapshot, "Refresh jobs"));
    assert!(snapshot_has_text(&snapshot, "Clear jobs"));
    let root = view.tree().root();
    match node_by_key(root, "request-panel") {
        Some(UiNode::Panel { label, .. }) => {
            assert_eq!(label.as_deref(), Some("Automation job request"));
        }
        other => panic!("the automation request region must be a labeled panel: {other:?}"),
    }
    match node_by_key(root, "history-panel") {
        Some(UiNode::Panel { label, .. }) => {
            assert_eq!(label.as_deref(), Some("Automation job history"));
        }
        other => panic!("the automation history region must be a labeled panel: {other:?}"),
    }
    match node_by_key(root, "job-scroll") {
        Some(UiNode::Scroll { label, .. }) => {
            assert_eq!(label.as_deref(), Some("Automation job list"));
        }
        other => panic!("the automation job list must be a labeled scroll node: {other:?}"),
    }
    assert!(
        snapshot_node_count(&snapshot) < 64,
        "the empty automation view must stay minimal"
    );
    // The independent bundle works with no model provider and no private
    // default-loop or Chat plugin mounted.
    assert!(
        !snapshot_texts(&snapshot)
            .iter()
            .any(|text| text.to_ascii_lowercase().contains("chat")),
        "the automation app must contain no chat concept"
    );
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop automation app");
    let error = expect_err(runtime.ui_snapshot(&instance), "stopped snapshot");
    assert_eq!(error.code(), RuntimeErrorCode::InstanceNotFound);
}

#[test]
fn automation_ui_compose_select_filter_and_submit_round_trip_updates_state_and_snapshot() {
    let runtime = Runtime::without_provider();
    let instance = start_automation(&runtime);
    let initial = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let initial_revision = initial.revision();

    let composed = compose_input(&runtime, &instance, &initial, "hello automation");
    assert!(composed.revision() > initial_revision);
    assert_eq!(
        text_input_value(&composed, "task-input").as_deref(),
        Some("hello automation")
    );
    assert_eq!(
        text_by_key(&composed, "automation-status").as_deref(),
        Some("Status: Ready")
    );
    // The earlier action tokens are stale after a re-render.
    let stale = UiActionRequest::new(action_token(&initial, "submit-button"), empty_map());
    let error = expect_err(block_on(runtime.dispatch_ui_action(stale)), "stale action");
    assert_eq!(error.code(), RuntimeErrorCode::UiActionRejected);

    let selected = dispatch_action_on(
        &runtime,
        &instance,
        &composed,
        "operation-select",
        HostValue::map([("selected".to_owned(), HostValue::String("words".to_owned()))]),
    );
    assert_eq!(
        select_value(&selected, "operation-select").as_deref(),
        Some("words")
    );
    assert_eq!(
        text_input_value(&selected, "task-input").as_deref(),
        Some("hello automation")
    );

    let filtered = dispatch_action_on(
        &runtime,
        &instance,
        &selected,
        "hide-finished",
        HostValue::map([("checked".to_owned(), HostValue::Bool(true))]),
    );
    assert_eq!(checkbox_checked(&filtered, "hide-finished"), Some(true));
    assert_eq!(
        text_by_key(&filtered, "automation-filter").as_deref(),
        Some("Showing active jobs only")
    );

    // Submitting through the primary button runs the Lua job callback on the
    // runtime host thread/owner realm and clears the accepted draft.
    let submitted =
        dispatch_action_on(&runtime, &instance, &filtered, "submit-button", empty_map());
    assert!(
        submitted.revision() > filtered.revision(),
        "the submit action must publish a new snapshot revision"
    );
    assert_eq!(
        text_input_value(&submitted, "task-input").as_deref(),
        Some("")
    );
    let finished = wait_for_snapshot(&runtime, &instance, "words job completes", |snapshot| {
        text_by_key(snapshot, "automation-summary").as_deref()
            == Some("Jobs: 1 tracked, 0 active, 1 finished")
    });
    let status = text_by_key(&finished, "automation-status").unwrap_or_default();
    assert!(
        status.starts_with("Status: Submitted job:"),
        "the submitted status must name the job: {status}"
    );
    // The active-only filter hides the finished job and shows the filtered
    // empty state while the summary still counts it.
    assert!(snapshot_has_text(&finished, EMPTY_FILTERED_TEXT));
    assert!(
        !snapshot_texts(&finished)
            .iter()
            .any(|text| text.contains("| words | succeeded")),
        "the finished job must stay hidden while the filter is enabled"
    );

    let unfiltered = dispatch_action_on(
        &runtime,
        &instance,
        &finished,
        "hide-finished",
        HostValue::map([("checked".to_owned(), HostValue::Bool(false))]),
    );
    assert_eq!(checkbox_checked(&unfiltered, "hide-finished"), Some(false));
    assert_eq!(
        text_by_key(&unfiltered, "automation-filter").as_deref(),
        Some("Showing all jobs")
    );
    let texts = snapshot_texts(&unfiltered);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("| words | succeeded")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text == "Result: 2 words, 1 lines, 16 bytes"),
        "{texts:?}"
    );
    assert!(texts.iter().any(|text| text == "Input: hello automation"));
    let job_select_selected = select_value(&unfiltered, "job-select");
    assert!(
        job_select_selected
            .as_deref()
            .is_some_and(|value| value.starts_with("job:")),
        "the accepted job must be selected: {job_select_selected:?}"
    );
    let options = select_options(&unfiltered, "job-select");
    assert_eq!(options.len(), 1);
    assert!(options[0].1.contains("words (succeeded)"), "{options:?}");

    // The list command exposes the same bounded state as owned data.
    let current_status = text_by_key(&unfiltered, "automation-status").unwrap_or_default();
    let listed = run_command(&runtime, &instance, "list", HostValue::Null);
    assert_eq!(listed.get("ok"), Some(&HostValue::Bool(true)));
    assert_eq!(integer_field(&listed, "count"), 1);
    assert_eq!(integer_field(&listed, "active"), 0);
    assert_eq!(integer_field(&listed, "finished"), 1);
    assert_eq!(
        string_field(&listed, "status"),
        current_status.trim_start_matches("Status: ")
    );
    let entries = listed
        .get("entries")
        .and_then(HostValue::as_array)
        .unwrap_or_else(|| panic!("list entries must be an array: {listed:?}"));
    assert_eq!(entries.len(), 1);
    assert_eq!(string_field(&entries[0], "operation"), "words");
    assert_eq!(string_field(&entries[0], "state"), "succeeded");
    assert_eq!(
        string_field(&entries[0], "detail"),
        "2 words, 1 lines, 16 bytes"
    );
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop automation app");
}

#[test]
fn automation_rejects_malformed_oversized_and_unknown_inputs_without_losing_state() {
    let runtime = Runtime::without_provider();
    let instance = start_automation(&runtime);
    let initial = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let mut snapshot = compose_input(&runtime, &instance, &initial, "keep this input");
    let mut revision = snapshot.revision();

    // Malformed UI actions fail closed and keep the composed draft, operation,
    // filter and job state intact.
    let action_cases: Vec<(&str, &str, HostValue, &str)> = vec![
        (
            "compose wrong value type",
            "task-input",
            HostValue::map([("value".to_owned(), HostValue::Integer(7))]),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "compose unknown field",
            "task-input",
            HostValue::map([
                ("value".to_owned(), HostValue::String("changed".to_owned())),
                ("extra".to_owned(), HostValue::Bool(true)),
            ]),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "compose oversized value",
            "task-input",
            HostValue::map([(
                "value".to_owned(),
                HostValue::String("x".repeat(MAX_INPUT_BYTES + 1)),
            )]),
            "AUTOMATION_INPUT_TOO_LARGE",
        ),
        (
            "select unknown operation",
            "operation-select",
            HostValue::map([(
                "selected".to_owned(),
                HostValue::String("unknown".to_owned()),
            )]),
            "AUTOMATION_UNKNOWN_OPERATION",
        ),
        (
            "select missing selected",
            "operation-select",
            empty_map(),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "filter wrong type",
            "hide-finished",
            HostValue::map([("checked".to_owned(), HostValue::String("yes".to_owned()))]),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "select unknown job",
            "job-select",
            HostValue::map([(
                "selected".to_owned(),
                HostValue::String("job:999999".to_owned()),
            )]),
            "AUTOMATION_UNKNOWN_JOB",
        ),
        (
            "submit with unknown field",
            "submit-button",
            HostValue::map([("extra".to_owned(), HostValue::Bool(true))]),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "cancel with no selected job",
            "cancel-button",
            empty_map(),
            "AUTOMATION_NO_JOB_SELECTED",
        ),
    ];
    for (label, key, values, expected_code) in action_cases {
        snapshot = dispatch_action_on(&runtime, &instance, &snapshot, key, values);
        assert!(snapshot.revision() > revision, "{label}: must re-render");
        revision = snapshot.revision();
        let status = text_by_key(&snapshot, "automation-status").unwrap_or_default();
        assert!(
            status.contains(expected_code),
            "{label}: status `{status}` must surface {expected_code}"
        );
        assert_eq!(
            text_input_value(&snapshot, "task-input").as_deref(),
            Some("keep this input"),
            "{label}: rejected action must keep the composed draft"
        );
        assert_eq!(
            select_value(&snapshot, "operation-select").as_deref(),
            Some("checksum"),
            "{label}: rejected action must keep the selected operation"
        );
        assert_eq!(
            checkbox_checked(&snapshot, "hide-finished"),
            Some(false),
            "{label}: rejected action must keep the filter"
        );
        assert_eq!(
            text_by_key(&snapshot, "automation-summary").as_deref(),
            Some("Jobs: 0 tracked, 0 active, 0 finished"),
            "{label}: rejected action must not create a job"
        );
    }

    let oversized = "x".repeat(MAX_INPUT_BYTES + 1);
    let command_cases: Vec<(&str, &str, HostValue, &str)> = vec![
        (
            "submit empty",
            "submit",
            submit_input(""),
            "AUTOMATION_EMPTY_INPUT",
        ),
        (
            "submit whitespace",
            "submit",
            submit_input("   "),
            "AUTOMATION_EMPTY_INPUT",
        ),
        (
            "submit oversized",
            "submit",
            submit_input(&oversized),
            "AUTOMATION_INPUT_TOO_LARGE",
        ),
        (
            "submit non-string",
            "submit",
            HostValue::map([("input".to_owned(), HostValue::Integer(7))]),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "submit unknown field",
            "submit",
            HostValue::map([
                ("input".to_owned(), HostValue::String("hi".to_owned())),
                ("extra".to_owned(), HostValue::Bool(true)),
            ]),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "submit ambiguous input and text",
            "submit",
            HostValue::map([
                ("input".to_owned(), HostValue::String("hi".to_owned())),
                ("text".to_owned(), HostValue::String("also hi".to_owned())),
            ]),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "submit missing input",
            "submit",
            empty_map(),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "submit non-table",
            "submit",
            HostValue::String("hi".to_owned()),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "submit unknown operation",
            "submit",
            submit_input_operation("hi", "unknown"),
            "AUTOMATION_UNKNOWN_OPERATION",
        ),
        (
            "cancel unknown job",
            "cancel",
            HostValue::map([(
                "job_id".to_owned(),
                HostValue::String("job:999999".to_owned()),
            )]),
            "AUTOMATION_UNKNOWN_JOB",
        ),
        (
            "cancel missing job_id",
            "cancel",
            empty_map(),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "cancel non-table",
            "cancel",
            HostValue::String("job:1".to_owned()),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "refresh unknown field",
            "refresh",
            HostValue::map([("extra".to_owned(), HostValue::Bool(true))]),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "list unknown field",
            "list",
            HostValue::map([("extra".to_owned(), HostValue::Bool(true))]),
            "AUTOMATION_INVALID_REQUEST",
        ),
        (
            "clear unknown field",
            "clear",
            HostValue::map([("extra".to_owned(), HostValue::Bool(true))]),
            "AUTOMATION_INVALID_REQUEST",
        ),
    ];
    for (label, command, input, expected_code) in command_cases {
        let reply = run_command(&runtime, &instance, command, input);
        assert_eq!(
            reject_code(&reply),
            expected_code,
            "{label}: rejection must carry the stable code"
        );
        snapshot = wait_for_command_status(&runtime, &instance, revision, expected_code);
        revision = snapshot.revision();
        assert_eq!(
            text_input_value(&snapshot, "task-input").as_deref(),
            Some("keep this input"),
            "{label}: rejected command must keep the composed draft"
        );
        assert_eq!(
            select_value(&snapshot, "operation-select").as_deref(),
            Some("checksum"),
            "{label}: rejected command must keep the operation"
        );
        assert_eq!(
            text_by_key(&snapshot, "automation-summary").as_deref(),
            Some("Jobs: 0 tracked, 0 active, 0 finished"),
            "{label}: rejected command must not create a job"
        );
        assert!(
            snapshot_has_text(&snapshot, EMPTY_JOBS_TEXT),
            "{label}: the empty job state must stay visible"
        );
    }

    // A draft cleared through compose rejects a null submit without creating
    // jobs or inventing input.
    let cleared_draft = dispatch_action_on(
        &runtime,
        &instance,
        &snapshot,
        "task-input",
        HostValue::map([("value".to_owned(), HostValue::String(String::new()))]),
    );
    assert_eq!(
        text_input_value(&cleared_draft, "task-input").as_deref(),
        Some("")
    );
    let reply = run_command(&runtime, &instance, "submit", HostValue::Null);
    assert_eq!(reject_code(&reply), "AUTOMATION_EMPTY_INPUT");
    let after = wait_for_command_status(
        &runtime,
        &instance,
        cleared_draft.revision(),
        "AUTOMATION_EMPTY_INPUT",
    );
    assert_eq!(text_input_value(&after, "task-input").as_deref(), Some(""));
    let listed = run_command(&runtime, &instance, "list", HostValue::Null);
    assert_eq!(integer_field(&listed, "count"), 0);
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop automation app");
}

#[test]
fn automation_jobs_run_fail_and_recover_with_bounded_results_and_labels() {
    let runtime = Runtime::without_provider();
    let instance = start_automation(&runtime);

    // Words operation through an explicit command input runs in a job and maps
    // its bounded result into the UI and host record.
    let words_reply = run_command(
        &runtime,
        &instance,
        "submit",
        submit_input_operation("hello automation world", "words"),
    );
    assert_eq!(
        words_reply.get("ok"),
        Some(&HostValue::Bool(true)),
        "{words_reply:?}"
    );
    let words_id = job_id_from_reply(&words_reply);
    let words_snapshot = wait_for_snapshot(&runtime, &instance, "words job result", |snapshot| {
        snapshot_texts(snapshot)
            .iter()
            .any(|text| text == "Result: 3 words, 1 lines, 22 bytes")
    });
    assert!(snapshot_texts(&words_snapshot)
        .iter()
        .any(|text| text == &format!("{words_id} | words | succeeded")));
    let words_record = expect_ok_label(runtime.job(&words_id), "words job record");
    assert_eq!(words_record.state(), JobState::Succeeded);
    assert_eq!(
        words_record.label(),
        "automation words: hello automation world"
    );
    let words_result = words_record
        .result()
        .unwrap_or_else(|| panic!("the words job must carry a result"));
    assert_eq!(
        words_result.get("operation"),
        Some(&HostValue::String("words".to_owned()))
    );
    assert_eq!(words_result.get("words"), Some(&HostValue::Integer(3)));
    assert_eq!(words_result.get("lines"), Some(&HostValue::Integer(1)));
    assert_eq!(words_result.get("bytes"), Some(&HostValue::Integer(22)));

    // Parsing valid pairs succeeds with an ordered key summary.
    let pairs_reply = run_command(
        &runtime,
        &instance,
        "submit",
        submit_input_operation("host=alpha;port=8080", "pairs"),
    );
    let pairs_id = job_id_from_reply(&pairs_reply);
    let pairs_snapshot = wait_for_snapshot(&runtime, &instance, "pairs job result", |snapshot| {
        snapshot_texts(snapshot)
            .iter()
            .any(|text| text == "Result: 2 pairs: host,port")
    });
    assert!(snapshot_texts(&pairs_snapshot)
        .iter()
        .any(|text| text == &format!("{pairs_id} | pairs | succeeded")));
    let pairs_record = expect_ok_label(runtime.job(&pairs_id), "pairs job record");
    assert_eq!(pairs_record.state(), JobState::Succeeded);

    // Malformed pairs fail only that job with a bounded structured failure
    // while the earlier successful results stay visible.
    let failed_reply = run_command(
        &runtime,
        &instance,
        "submit",
        submit_input_operation("not a pair", "pairs"),
    );
    assert_eq!(
        failed_reply.get("ok"),
        Some(&HostValue::Bool(true)),
        "{failed_reply:?}"
    );
    let failed_id = job_id_from_reply(&failed_reply);
    let failed_snapshot = wait_for_snapshot(&runtime, &instance, "failed pairs job", |snapshot| {
        snapshot_texts(snapshot)
            .iter()
            .any(|text| text == &format!("{failed_id} | pairs | failed"))
    });
    let error_lines: Vec<String> = snapshot_texts(&failed_snapshot)
        .into_iter()
        .filter(|text| text.starts_with("Error: CALLBACK_FAILED:"))
        .collect();
    assert_eq!(
        error_lines.len(),
        1,
        "one failed job must render one bounded error line: {:?}",
        snapshot_texts(&failed_snapshot)
    );
    assert!(
        error_lines[0].contains("AUTOMATION_INVALID_PAIRS"),
        "the job error must keep the app failure marker: {:?}",
        error_lines
    );
    assert!(snapshot_texts(&failed_snapshot)
        .iter()
        .any(|text| text == "Result: 2 pairs: host,port"));
    let failed_record = expect_ok_label(runtime.job(&failed_id), "failed job record");
    assert_eq!(failed_record.state(), JobState::Failed);
    let failure = failed_record
        .failure()
        .unwrap_or_else(|| panic!("the failed job must carry a failure"));
    assert_eq!(failure.code(), "CALLBACK_FAILED");
    assert!(
        failure.message().contains("AUTOMATION_INVALID_PAIRS"),
        "{failure:?}"
    );
    assert!(failed_record.result().is_none());

    // A later valid job still succeeds after a failed job.
    let checksum_reply = run_command(
        &runtime,
        &instance,
        "submit",
        submit_input_operation("hello", "checksum"),
    );
    let checksum_id = job_id_from_reply(&checksum_reply);
    let checksum_snapshot =
        wait_for_snapshot(&runtime, &instance, "checksum job result", |snapshot| {
            snapshot_texts(snapshot)
                .iter()
                .any(|text| text == "Result: checksum 4f9f2cab (5 bytes)")
        });
    assert!(snapshot_texts(&checksum_snapshot)
        .iter()
        .any(|text| text == &format!("{checksum_id} | checksum | succeeded")));
    assert_eq!(
        text_by_key(&checksum_snapshot, "automation-summary").as_deref(),
        Some("Jobs: 4 tracked, 0 active, 4 finished")
    );

    // Selecting a tracked job through the controlled job select updates the
    // selection, and refresh reconciles every record without losing it.
    let selected_snapshot = dispatch_action_on(
        &runtime,
        &instance,
        &checksum_snapshot,
        "job-select",
        HostValue::map([(
            "selected".to_owned(),
            HostValue::String(words_id.to_string()),
        )]),
    );
    assert_eq!(
        select_value(&selected_snapshot, "job-select").as_deref(),
        Some(words_id.to_string().as_str())
    );
    assert_eq!(
        text_by_key(&selected_snapshot, "automation-status").as_deref(),
        Some("Status: Ready")
    );

    let before_refresh = selected_snapshot.revision();
    let refreshed = run_command(&runtime, &instance, "refresh", HostValue::Null);
    assert_eq!(
        refreshed.get("ok"),
        Some(&HostValue::Bool(true)),
        "{refreshed:?}"
    );
    assert_eq!(integer_field(&refreshed, "count"), 4);
    assert_eq!(integer_field(&refreshed, "active"), 0);
    assert_eq!(integer_field(&refreshed, "finished"), 4);
    assert_eq!(integer_field(&refreshed, "dropped"), 0);
    let refreshed_snapshot =
        wait_for_command_status(&runtime, &instance, before_refresh, "Refreshed 4 jobs");
    assert_eq!(
        text_by_key(&refreshed_snapshot, "automation-summary").as_deref(),
        Some("Jobs: 4 tracked, 0 active, 4 finished")
    );
    assert_eq!(
        select_value(&refreshed_snapshot, "job-select").as_deref(),
        Some(words_id.to_string().as_str())
    );

    // Maximum-size input is accepted and keeps the host job label, preview and
    // UI detail bounded.
    let max_input = "z".repeat(MAX_INPUT_BYTES);
    let long_reply = run_command(
        &runtime,
        &instance,
        "submit",
        submit_input_operation(&max_input, "checksum"),
    );
    assert_eq!(
        long_reply.get("ok"),
        Some(&HostValue::Bool(true)),
        "{long_reply:?}"
    );
    let long_label = string_field(&long_reply, "label");
    assert!(
        long_label.len() <= 128,
        "job label must be bounded: {}",
        long_label.len()
    );
    let long_id = job_id_from_reply(&long_reply);
    let long_snapshot = wait_for_snapshot(&runtime, &instance, "long job result", |snapshot| {
        snapshot_texts(snapshot)
            .iter()
            .any(|text| text == &format!("{long_id} | checksum | succeeded"))
    });
    let input_lines: Vec<String> = snapshot_texts(&long_snapshot)
        .into_iter()
        .filter(|text| text.ends_with("...") && text.starts_with("Input: z"))
        .collect();
    assert_eq!(
        input_lines.len(),
        1,
        "the long input preview must be truncated"
    );
    assert!(
        input_lines[0].len() <= "Input: ".len() + 64,
        "the preview must stay bounded: {}",
        input_lines[0].len()
    );
    assert!(snapshot_node_count(&long_snapshot) < 256);
    let listed = run_command(&runtime, &instance, "list", HostValue::Null);
    assert_eq!(integer_field(&listed, "count"), 5);
    assert_eq!(string_field(&listed, "selected_job"), long_id.to_string());
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop automation app");
}

#[test]
fn automation_cancel_clear_history_bounds_and_instance_isolation_hold() {
    let runtime = runtime_with_job_limits(8, 1);
    let instance = start_automation(&runtime);

    // A pending host job fills the single concurrency slot so the app job
    // stays queued and can be cancelled before its Lua callback runs.
    let blocker = pending_host_job(&runtime, &instance, "test-blocker");
    let queued_reply = run_command(
        &runtime,
        &instance,
        "submit",
        submit_input_operation("queued work", "words"),
    );
    assert_eq!(
        queued_reply.get("ok"),
        Some(&HostValue::Bool(true)),
        "{queued_reply:?}"
    );
    let queued_id = job_id_from_reply(&queued_reply);
    let queued_snapshot = wait_for_snapshot(&runtime, &instance, "queued job", |snapshot| {
        snapshot_texts(snapshot)
            .iter()
            .any(|text| text == &format!("{queued_id} | words | queued"))
    });
    assert_eq!(
        text_by_key(&queued_snapshot, "automation-summary").as_deref(),
        Some("Jobs: 1 tracked, 1 active, 0 finished")
    );
    assert_eq!(
        runtime.job(&queued_id).map(|record| record.state()),
        Ok(JobState::Queued)
    );

    // The accepted submit selected the new job, so the cancel button cancels
    // it through the authorized UI action path.
    let cancelled_snapshot = dispatch_action_on(
        &runtime,
        &instance,
        &queued_snapshot,
        "cancel-button",
        empty_map(),
    );
    let cancelled = wait_for_snapshot(&runtime, &instance, "queued job cancelled", |snapshot| {
        snapshot_texts(snapshot)
            .iter()
            .any(|text| text == &format!("{queued_id} | words | cancelled"))
    });
    assert!(snapshot_texts(&cancelled)
        .iter()
        .any(|text| text == "State: Cancelled"));
    assert_eq!(
        text_by_key(&cancelled, "automation-summary").as_deref(),
        Some("Jobs: 1 tracked, 0 active, 1 finished")
    );
    let status = text_by_key(&cancelled, "automation-status").unwrap_or_default();
    assert!(
        status.contains("Cancelled job:"),
        "the cancel action must report the settled cancellation: {status}"
    );
    assert!(
        cancelled.revision() >= cancelled_snapshot.revision(),
        "the cancelled state must be published after the action snapshot"
    );
    assert_eq!(
        runtime.job(&queued_id).map(|record| record.state()),
        Ok(JobState::Cancelled)
    );

    // Cancelling an already terminal job is idempotent and reports it without
    // creating a duplicate entry.
    let before_repeat = snapshot_revision(&runtime, &instance);
    let repeat = run_command(
        &runtime,
        &instance,
        "cancel",
        HostValue::map([(
            "job_id".to_owned(),
            HostValue::String(queued_id.to_string()),
        )]),
    );
    assert_eq!(repeat.get("ok"), Some(&HostValue::Bool(true)), "{repeat:?}");
    assert_eq!(repeat.get("cancelled"), Some(&HostValue::Bool(false)));
    assert_eq!(string_field(&repeat, "state"), "cancelled");
    assert!(string_field(&repeat, "status").contains("is already cancelled"));
    let repeat_snapshot =
        wait_for_command_status(&runtime, &instance, before_repeat, "is already cancelled");
    assert_eq!(
        text_by_key(&repeat_snapshot, "automation-summary").as_deref(),
        Some("Jobs: 1 tracked, 0 active, 1 finished")
    );
    cancel_host_job(&runtime, blocker.job_id());

    // Submit 17 more jobs; the bounded app history evicts the oldest terminal
    // records first while keeping every snapshot tree bounded.
    let mut submitted_ids = Vec::new();
    let mut last_snapshot = repeat_snapshot;
    for index in 1..=MAX_JOBS + 1 {
        let input = format!("job {index}");
        let reply = run_command(
            &runtime,
            &instance,
            "submit",
            submit_input_operation(&input, "words"),
        );
        assert_eq!(
            reply.get("ok"),
            Some(&HostValue::Bool(true)),
            "job {index}: {reply:?}"
        );
        let job_id = job_id_from_reply(&reply);
        submitted_ids.push(job_id);
        last_snapshot = wait_for_snapshot(
            &runtime,
            &instance,
            &format!("job {index} completes"),
            |snapshot| {
                snapshot_texts(snapshot)
                    .iter()
                    .any(|text| text == &format!("{job_id} | words | succeeded"))
            },
        );
    }
    let bounds_list = run_command(&runtime, &instance, "list", HostValue::Null);
    assert_eq!(integer_field(&bounds_list, "count"), MAX_JOBS as i64);
    assert_eq!(integer_field(&bounds_list, "active"), 0);
    assert_eq!(integer_field(&bounds_list, "finished"), MAX_JOBS as i64);
    let oldest_kept_id = submitted_ids[1];
    let newest_id = match submitted_ids.last() {
        Some(id) => *id,
        None => panic!("the test submitted jobs"),
    };
    let entries = bounds_list
        .get("entries")
        .and_then(HostValue::as_array)
        .unwrap_or_else(|| panic!("list entries must be an array: {bounds_list:?}"));
    assert_eq!(entries.len(), MAX_JOBS);
    assert!(
        !entries
            .iter()
            .any(|entry| string_field(entry, "job_id") == queued_id.to_string()),
        "the oldest cancelled record must be evicted first"
    );
    assert!(
        !entries
            .iter()
            .any(|entry| string_field(entry, "job_id") == submitted_ids[0].to_string()),
        "the oldest finished job must be evicted first"
    );
    assert!(entries
        .iter()
        .any(|entry| string_field(entry, "job_id") == oldest_kept_id.to_string()));
    assert!(entries
        .iter()
        .any(|entry| string_field(entry, "job_id") == newest_id.to_string()));
    let texts = snapshot_texts(&last_snapshot);
    assert!(
        !texts.iter().any(|text| text == "Input: job 1"),
        "the evicted job must leave the rendered snapshot"
    );
    assert!(
        texts
            .iter()
            .any(|text| text == &format!("Input: job {}", MAX_JOBS + 1)),
        "{texts:?}"
    );
    assert!(
        snapshot_node_count(&last_snapshot) < 256,
        "the bounded history snapshot must stay small"
    );

    // Clear cancels an active tracked job and resets the form and history. A
    // late waiter wake must not revive the cleared entry or bump the snapshot.
    let blocker_two = pending_host_job(&runtime, &instance, "test-blocker-two");
    let active_reply = run_command(
        &runtime,
        &instance,
        "submit",
        submit_input_operation("clear active", "words"),
    );
    let active_id = job_id_from_reply(&active_reply);
    wait_for_snapshot(&runtime, &instance, "active job queued", |snapshot| {
        snapshot_texts(snapshot)
            .iter()
            .any(|text| text == &format!("{active_id} | words | queued"))
    });
    let composed = compose_input(
        &runtime,
        &instance,
        &expect_ok_label(runtime.ui_snapshot(&instance), "snapshot before clear"),
        "draft to clear",
    );
    let cleared_snapshot =
        dispatch_action_on(&runtime, &instance, &composed, "clear-button", empty_map());
    assert_eq!(
        text_input_value(&cleared_snapshot, "task-input").as_deref(),
        Some("")
    );
    assert_eq!(
        select_value(&cleared_snapshot, "operation-select").as_deref(),
        Some("checksum")
    );
    assert_eq!(
        checkbox_checked(&cleared_snapshot, "hide-finished"),
        Some(false)
    );
    assert!(snapshot_has_text(&cleared_snapshot, EMPTY_JOBS_TEXT));
    assert_eq!(
        text_by_key(&cleared_snapshot, "automation-status").as_deref(),
        Some("Status: Ready")
    );
    assert_eq!(
        text_by_key(&cleared_snapshot, "automation-summary").as_deref(),
        Some("Jobs: 0 tracked, 0 active, 0 finished")
    );
    assert_eq!(select_options(&cleared_snapshot, "job-select"), Vec::new());
    assert_eq!(
        runtime.job(&active_id).map(|record| record.state()),
        Ok(JobState::Cancelled)
    );
    let clear_revision = cleared_snapshot.revision();
    assert_eq!(snapshot_revision(&runtime, &instance), clear_revision);
    cancel_host_job(&runtime, blocker_two.job_id());
    // Quiescence probe: submit a probe job and wait for its terminal
    // snapshot so the automation UI/rendering path remains responsive after
    // clear. The cleared job's own waiter ordering is covered deterministically
    // by the realm-visible resumed-marker test below; the cleared job must not
    // revive the dropped entry.
    let probe_reply = run_command(
        &runtime,
        &instance,
        "submit",
        submit_input_operation("quiescence probe", "checksum"),
    );
    assert_eq!(
        probe_reply.get("ok"),
        Some(&HostValue::Bool(true)),
        "{probe_reply:?}"
    );
    let probe_id = job_id_from_reply(&probe_reply);
    let probe_snapshot = wait_for_snapshot(
        &runtime,
        &instance,
        "quiescence probe completes",
        |snapshot| {
            snapshot_texts(snapshot)
                .iter()
                .any(|text| text == &format!("{probe_id} | checksum | succeeded"))
        },
    );
    assert!(
        probe_snapshot.revision() > clear_revision,
        "the coordinated probe must publish a later revision"
    );
    assert!(
        !snapshot_texts(&probe_snapshot)
            .iter()
            .any(|text| text.contains(&active_id.to_string())),
        "the cleared job must not be revived after the coordinated barrier"
    );
    let listed = run_command(&runtime, &instance, "list", HostValue::Null);
    assert_eq!(integer_field(&listed, "count"), 1);
    assert_eq!(integer_field(&listed, "active"), 0);
    let _cleared_probe = run_command(&runtime, &instance, "clear", HostValue::Null);
    let listed = run_command(&runtime, &instance, "list", HostValue::Null);
    assert_eq!(integer_field(&listed, "count"), 0);

    // Stop cleanup revokes commands, views and job records; a second instance
    // starts with isolated state and its own jobs.
    let retained_id = oldest_kept_id;
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop first app");
    let error = expect_err(runtime.ui_snapshot(&instance), "stopped snapshot");
    assert_eq!(error.code(), RuntimeErrorCode::InstanceNotFound);
    let error = expect_err(
        block_on(runtime.run(&instance, "list", HostValue::Null)),
        "stopped command",
    );
    assert_eq!(error.code(), RuntimeErrorCode::InstanceNotFound);
    expect_err(runtime.job(&retained_id), "stopped job record");
    assert!(runtime.list_jobs(&instance).is_err());

    let other = start_automation(&runtime);
    let other_snapshot = expect_ok_label(runtime.ui_snapshot(&other), "other snapshot");
    assert!(snapshot_has_text(&other_snapshot, EMPTY_JOBS_TEXT));
    let other_list = run_command(&runtime, &other, "list", HostValue::Null);
    assert_eq!(integer_field(&other_list, "count"), 0);
    let other_reply = run_command(
        &runtime,
        &other,
        "submit",
        submit_input_operation("isolated", "checksum"),
    );
    assert_eq!(
        other_reply.get("ok"),
        Some(&HostValue::Bool(true)),
        "{other_reply:?}"
    );
    let other_id = job_id_from_reply(&other_reply);
    assert_ne!(other_id, active_id);
    wait_for_snapshot(&runtime, &other, "other job completes", |snapshot| {
        snapshot_texts(snapshot)
            .iter()
            .any(|text| text == &format!("{other_id} | checksum | succeeded"))
    });
    expect_ok_label(block_on(runtime.stop_app(&other)), "stop other app");
}

#[test]
fn automation_job_limits_surface_host_capacity_and_tracked_history_full_fail_closed() {
    // Host capacity rejection surfaces the structured JOB_FULL code and keeps
    // the composed draft and existing state.
    let runtime = runtime_with_job_limits(1, 1);
    let instance = start_automation(&runtime);
    let initial = expect_ok_label(runtime.ui_snapshot(&instance), "initial snapshot");
    let composed = compose_input(&runtime, &instance, &initial, "hello");
    let blocker = pending_host_job(&runtime, &instance, "test-capacity");
    let rejected_snapshot =
        dispatch_action_on(&runtime, &instance, &composed, "submit-button", empty_map());
    let status = text_by_key(&rejected_snapshot, "automation-status").unwrap_or_default();
    assert!(
        status.contains("JOB_FULL"),
        "the host capacity rejection must surface JOB_FULL: {status}"
    );
    assert_eq!(
        text_input_value(&rejected_snapshot, "task-input").as_deref(),
        Some("hello")
    );
    assert_eq!(
        text_by_key(&rejected_snapshot, "automation-summary").as_deref(),
        Some("Jobs: 0 tracked, 0 active, 0 finished")
    );
    let before_refresh = snapshot_revision(&runtime, &instance);
    let reply = run_command(&runtime, &instance, "submit", submit_input("hello"));
    assert_eq!(reject_code(&reply), "JOB_FULL");
    let refreshed_after_rejection =
        wait_for_command_status(&runtime, &instance, before_refresh, "JOB_FULL");
    assert_eq!(
        text_by_key(&refreshed_after_rejection, "automation-summary").as_deref(),
        Some("Jobs: 0 tracked, 0 active, 0 finished")
    );
    cancel_host_job(&runtime, blocker.job_id());
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop capacity app");

    // With roomy host capacity and one concurrency slot filled by a pending
    // host job, 16 active app jobs fill the tracked history; the 17th rejects
    // with AUTOMATION_HISTORY_FULL before reaching the host, and clear cancels
    // every active tracked job.
    let runtime = runtime_with_job_limits(32, 1);
    let instance = start_automation(&runtime);
    let blocker = pending_host_job(&runtime, &instance, "test-history");
    let mut active_ids = Vec::new();
    for index in 1..=MAX_JOBS {
        let reply = run_command(
            &runtime,
            &instance,
            "submit",
            submit_input_operation(&format!("active {index}"), "checksum"),
        );
        assert_eq!(reply.get("ok"), Some(&HostValue::Bool(true)), "{reply:?}");
        active_ids.push(job_id_from_reply(&reply));
    }
    let full_list = run_command(&runtime, &instance, "list", HostValue::Null);
    assert_eq!(integer_field(&full_list, "count"), MAX_JOBS as i64);
    assert_eq!(integer_field(&full_list, "active"), MAX_JOBS as i64);
    assert_eq!(integer_field(&full_list, "finished"), 0);
    for job_id in &active_ids {
        assert_eq!(
            runtime.job(job_id).map(|record| record.state()),
            Ok(JobState::Queued)
        );
    }
    let before_full = snapshot_revision(&runtime, &instance);
    let overflow = run_command(
        &runtime,
        &instance,
        "submit",
        submit_input_operation("overflow", "checksum"),
    );
    assert_eq!(reject_code(&overflow), "AUTOMATION_HISTORY_FULL");
    let full_snapshot =
        wait_for_command_status(&runtime, &instance, before_full, "AUTOMATION_HISTORY_FULL");
    assert_eq!(
        text_by_key(&full_snapshot, "automation-summary").as_deref(),
        Some("Jobs: 16 tracked, 16 active, 0 finished")
    );
    let draft_snapshot = compose_input(&runtime, &instance, &full_snapshot, "still here");
    let rejected_ui = dispatch_action_on(
        &runtime,
        &instance,
        &draft_snapshot,
        "submit-button",
        empty_map(),
    );
    assert!(text_by_key(&rejected_ui, "automation-status")
        .unwrap_or_default()
        .contains("AUTOMATION_HISTORY_FULL"));
    assert_eq!(
        text_input_value(&rejected_ui, "task-input").as_deref(),
        Some("still here")
    );
    assert_eq!(
        text_by_key(&rejected_ui, "automation-summary").as_deref(),
        Some("Jobs: 16 tracked, 16 active, 0 finished")
    );

    let before_clear = rejected_ui.revision();
    let cleared = run_command(&runtime, &instance, "clear", HostValue::Null);
    assert_eq!(
        cleared.get("ok"),
        Some(&HostValue::Bool(true)),
        "{cleared:?}"
    );
    assert_eq!(cleared.get("cleared"), Some(&HostValue::Bool(true)));
    assert_eq!(integer_field(&cleared, "cancelled"), MAX_JOBS as i64);
    let cleared_snapshot = wait_for_command_status(&runtime, &instance, before_clear, "Ready");
    assert!(snapshot_has_text(&cleared_snapshot, EMPTY_JOBS_TEXT));
    assert_eq!(
        text_by_key(&cleared_snapshot, "automation-summary").as_deref(),
        Some("Jobs: 0 tracked, 0 active, 0 finished")
    );
    for job_id in &active_ids {
        assert_eq!(
            runtime.job(job_id).map(|record| record.state()),
            Ok(JobState::Cancelled)
        );
    }
    cancel_host_job(&runtime, blocker.job_id());
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop history app");
}

#[test]
fn a_cleared_job_waiter_resuming_after_its_continuation_does_not_invalidate_the_view() {
    let runtime = runtime_with_job_limits(4, 1);
    let package = LuaPackage::new(WAITER_DROP_APP_ID, "1.0.0")
        .provide("waiter.test.state")
        .with_source(PackageSource::inline(
            WAITER_DROP_SOURCE,
            format!("@{WAITER_DROP_APP_ID}/init.lua"),
        ));
    let instance = expect_ok_label(
        block_on(runtime.start_app(package, Vec::new())),
        "start waiter app",
    );
    let initial = expect_ok_label(runtime.ui_snapshot(&instance), "initial waiter snapshot");
    let initial_revision = initial.revision();

    let spec = expect_ok_label(
        JobSpec::new("waiter-blocker", HostValue::Null),
        "blocker spec",
    );
    let blocker = expect_ok_label(
        runtime.submit_job(&instance, WAITER_DROP_APP_ID, spec, |_context, _input| {
            Box::pin(std::future::pending::<Result<HostValue, JobFailure>>())
        }),
        "submit waiter blocker",
    );
    wait_until_host_job_running(&runtime, blocker.job_id(), "waiter blocker");

    let started = run_command(&runtime, &instance, "start_waiter", HostValue::Null);
    let job_id = job_id_from_reply(&started);
    assert_eq!(
        runtime.job(&job_id).map(|record| record.state()),
        Ok(JobState::Queued)
    );
    let dropped = run_command(&runtime, &instance, "drop_and_cancel", HostValue::Null);
    assert_eq!(
        dropped.get("dropped"),
        Some(&HostValue::Bool(true)),
        "{dropped:?}"
    );

    // The service state is set only after the tracked Lua waiter resumed from
    // its host continuation, so polling it is a deterministic quiescence
    // barrier rather than a fixed sleep. Once resumed, the cleared waiter must
    // not invalidate or publish a later snapshot revision.
    let waiter_state = wait_for_waiter_resumed(&runtime, &instance);
    assert_eq!(
        waiter_state.get("dropped"),
        Some(&HostValue::Bool(true)),
        "{waiter_state:?}"
    );
    assert!(
        string_field(&waiter_state, "error").contains("JOB_CANCELLED"),
        "the resumed waiter must observe the structured cancellation: {waiter_state:?}"
    );
    let after = expect_ok_label(
        runtime.ui_snapshot(&instance),
        "waiter snapshot after continuation",
    );
    assert_eq!(
        after.revision(),
        initial_revision,
        "a cleared job waiter must not invalidate the view after quiescence"
    );
    assert_eq!(
        text_by_key(&after, "waiter-root").as_deref(),
        Some("waiting"),
        "the dropped entry must not revive rendered state"
    );
    cancel_host_job(&runtime, blocker.job_id());
    expect_ok_label(block_on(runtime.stop_app(&instance)), "stop waiter app");
}
