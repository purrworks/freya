//! Contract tests for the runtime structured log sink and diagnostics surface.
//!
//! These tests drive the public `Runtime`/`RuntimeHandle` APIs and real Lua
//! packages. They assert the rules the wiring exists to preserve: accepted
//! `freya.log` records appear with exact owned content, monotonic never-reused
//! sequences and Rust-derived caller identity; Lua fields cannot spoof caller
//! metadata; entry-load, view, action, command, service, hook and job
//! callbacks can log; invalid, oversized, unbound, cancelled and full-sink
//! calls fail closed without evicting or corrupting accepted records; draining
//! or clearing frees capacity without resetting the sequence; records survive
//! instance stop; concurrent logging stays bounded and corruption-free; and
//! log records never become durable EventLog entries.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Barrier, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use freya_capabilities::{ScriptedGate, ScriptedGenerator};
use freya_runtime::{
    AppInstanceId, BackendHookMode, BackendHookRequest, EventLogKind, EventStreamId, HostLogLevel,
    HostValue, JobId, LuaPackage, MessageEvent, PackageSource, RealmLimits, Runtime,
    RuntimeErrorCode, RuntimeHandle, RuntimeLogRecord, UiActionRequest, UiActionToken, UiNode,
    ValueLimits,
};
use purr_kit::inference::Provider;

use common::{block_on, expect_ok};

const APP_ID: &str = "lua.log.app";

const LEVELS_APP: &str = r#"
freya.log.info("entry loading", {
    phase = "entry",
    nested = { count = 2, ok = true },
    tags = { "a", "b" }
})
freya.app.command("emit", function()
    local ok, error_message = pcall(function()
        freya.log.debug("debug message", { count = 2, nested = { ratio = 1.5 } })
        freya.log.info("info message")
        freya.log.warn("warn message", {})
        freya.log.error("error message", {
            app = "spoof.app",
            instance = "spoof.instance",
            run = "spoof.run",
            plugin = "spoof.plugin",
            secret = "field-value"
        })
    end)
    return { ok = ok, error = error_message and tostring(error_message) or "" }
end)
"#;

const CALLBACK_APP: &str = r#"
freya.log.info("callback entry", { phase = "entry" })
freya.ui.view("log.main", { slot = "main" }, function()
    freya.log.debug("view render", { source = "view" })
    return {
        type = "button",
        key = "btn",
        label = "Click",
        action = "click"
    }
end)
freya.ui.action("log.main", "click", function(arguments)
    freya.log.info("action click", { value = arguments.value })
    return { clicked = true }
end)
freya.context.register_service("log.service", function()
    freya.log.info("service call", { source = "service" })
    return { served = true }
end)
freya.hooks.register({ name = "log.hook", mode = "observe" }, function(payload)
    freya.log.warn("hook observe", { source = "hook" })
    return payload
end)
freya.app.command("command_log", function()
    freya.log.info("command log", { source = "command" })
    return { ok = true }
end)
freya.app.command("submit_job", function(input)
    local receipt = freya.jobs.submit({
        label = "log-job",
        input = { value = input.value },
        run = function(work)
            freya.log.error("job work", { source = "job", value = work.value })
            return { done = true }
        end
    })
    return receipt
end)
"#;

const CAPACITY_APP: &str = r#"
freya.app.command("emit", function(input)
    local first_ok, first_error = pcall(function()
        freya.log.info(input.first)
    end)
    local second_ok, second_error = pcall(function()
        freya.log.info(input.second)
    end)
    local third_ok, third_error = pcall(function()
        freya.log.warn(input.third, { credential = input.secret })
    end)
    return {
        first_ok = first_ok,
        first_error = first_error and tostring(first_error) or "",
        second_ok = second_ok,
        second_error = second_error and tostring(second_error) or "",
        third_ok = third_ok,
        third_error = third_error and tostring(third_error) or ""
    }
end)
"#;

const LIMITED_APP: &str = r#"
freya.app.command("invalid", function(input)
    local ok, error_message = pcall(function()
        if input.case == "msg" then
            freya.log.info(string.rep("a", 1025))
        elseif input.case == "many" then
            freya.log.info("ok", { a = 1, b = 2, c = 3 })
        elseif input.case == "deep" then
            freya.log.info("ok", { a = { b = { c = 1 } } })
        elseif input.case == "long" then
            freya.log.info("ok", { secret = string.rep("b", 1025) })
        elseif input.case == "nan" then
            freya.log.info("ok", { value = math.huge })
        elseif input.case == "fn" then
            freya.log.info("ok", { fn = function() end })
        else
            freya.log.info("ok", { tag = "x" })
        end
    end)
    return { ok = ok, error = error_message and tostring(error_message) or "" }
end)
"#;
const DURABLE_APP: &str = r#"
freya.log.info("entry durable check", { phase = "entry" })
freya.context.register_service("log.service", function()
    freya.log.info("service durable check", { phase = "service" })
    return { served = true }
end)
"#;

const PLUGIN_APP_SOURCE: &str = r#"
freya.app.command("hello", function()
    return { ok = true }
end)
"#;

const PLUGIN_SOURCE: &str = r#"
freya.log.info("plugin entry", { source = "plugin-entry" })
freya.context.register_service("log.plugin.service", function()
    freya.log.warn("plugin service", { source = "plugin-service" })
    return { served = true }
end)
"#;

const CANCELLED_RUN_APP: &str = r#"
freya.app.command("generate_then_log", function()
    local generate_ok = pcall(function()
        freya.llm.generate({ prompt = "go", model = "scripted/model" })
    end)
    local log_ok, log_error = pcall(function()
        freya.log.info("after cancel", { secret = "must-not-store" })
    end)
    return {
        generate_ok = generate_ok,
        log_ok = log_ok,
        log_error = log_error and tostring(log_error) or ""
    }
end)
"#;

const BURST_SOURCE: &str = r#"
freya.app.command("burst", function(input)
    local accepted = 0
    local rejected = 0
    local last_error = ""
    for index = 1, input.count do
        local ok, error_message = pcall(function()
            freya.log.info("burst-" .. input.tag .. "-" .. index, {
                tag = input.tag,
                index = index,
                nested = { marker = "intact" }
            })
        end)
        if ok then
            accepted = accepted + 1
        else
            rejected = rejected + 1
            last_error = tostring(error_message)
        end
    end
    return {
        accepted = accepted,
        rejected = rejected,
        last_error = last_error
    }
end)
"#;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn package(id: &str, source: &str) -> LuaPackage {
    LuaPackage::new(id, "1.0.0")
        .with_source(PackageSource::inline(source, format!("@{id}/init.lua")))
}

fn start_app(runtime: &Runtime, package: LuaPackage) -> AppInstanceId {
    expect_ok(block_on(runtime.start_app(package, Vec::new())))
}

fn string_input(fields: &[(&str, HostValue)]) -> HostValue {
    HostValue::map(
        fields
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone())),
    )
}

fn string_field<'a>(value: &'a HostValue, key: &str) -> &'a str {
    match value.get(key) {
        Some(HostValue::String(text)) => text,
        other => panic!("expected string field `{key}`, got {other:?}"),
    }
}

fn bool_field(value: &HostValue, key: &str) -> bool {
    match value.get(key) {
        Some(HostValue::Bool(value)) => *value,
        other => panic!("expected bool field `{key}`, got {other:?}"),
    }
}

fn first_action_token(tree: &freya_runtime::UiTree) -> UiActionToken {
    fn walk(node: &UiNode) -> Option<UiActionToken> {
        match node {
            UiNode::Column { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Panel { children, .. }
            | UiNode::Scroll { children, .. } => children.iter().find_map(walk),
            UiNode::Button { action, .. }
            | UiNode::TextInput { action, .. }
            | UiNode::Select { action, .. }
            | UiNode::Checkbox { action, .. } => Some(*action),
            UiNode::Spacer { .. }
            | UiNode::Divider { .. }
            | UiNode::Text { .. }
            | UiNode::Image { .. } => None,
        }
    }
    walk(tree.root()).unwrap_or_else(|| panic!("the view tree has no action node"))
}

fn find_message<'a>(records: &'a [RuntimeLogRecord], message: &str) -> &'a RuntimeLogRecord {
    records
        .iter()
        .find(|record| record.message == message)
        .unwrap_or_else(|| {
            panic!(
                "missing log record `{message}` in {:?}",
                records
                    .iter()
                    .map(|record| record.message.as_str())
                    .collect::<Vec<_>>()
            )
        })
}

fn record_sequences(records: &[RuntimeLogRecord]) -> Vec<u64> {
    records.iter().map(|record| record.sequence).collect()
}

fn scripted_provider() -> Provider {
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "hi"));
    Provider::new(Arc::new(generator))
}

#[test]
fn accepted_log_calls_record_owned_data_sequences_and_rust_caller_identity() {
    let runtime = Runtime::without_provider();
    assert_eq!(runtime.log_capacity(), Runtime::DEFAULT_LOG_CAPACITY);
    assert_eq!(Runtime::DEFAULT_LOG_CAPACITY, 256);
    assert_eq!(runtime.log_record_count(), 0);

    let instance = start_app(&runtime, package(APP_ID, LEVELS_APP));
    let after_start = runtime.log_records();
    assert_eq!(after_start.len(), 1);
    let entry = &after_start[0];
    assert_eq!(entry.sequence, 1);
    assert_eq!(entry.level, HostLogLevel::Info);
    assert_eq!(entry.message, "entry loading");
    assert_eq!(entry.app_id.as_deref(), Some(APP_ID));
    assert_eq!(entry.instance_id.as_deref(), Some(instance.as_str()));
    assert_eq!(entry.run_id, None);
    assert_eq!(entry.plugin_id.as_deref(), Some(APP_ID));
    assert_eq!(
        entry.fields,
        BTreeMap::from([
            (
                "nested".to_owned(),
                HostValue::map([
                    ("count".to_owned(), HostValue::Integer(2)),
                    ("ok".to_owned(), HostValue::Bool(true)),
                ])
            ),
            ("phase".to_owned(), HostValue::String("entry".to_owned())),
            (
                "tags".to_owned(),
                HostValue::Array(vec![
                    HostValue::String("a".to_owned()),
                    HostValue::String("b".to_owned()),
                ])
            ),
        ])
    );

    let outcome = expect_ok(block_on(runtime.run(&instance, "emit", HostValue::Null)));
    let map = outcome.value();
    assert!(bool_field(map, "ok"));
    assert_eq!(string_field(map, "error"), "");

    let records = runtime.log_records();
    assert_eq!(records.len(), 5);
    assert_eq!(record_sequences(&records), vec![1, 2, 3, 4, 5]);
    assert_eq!(
        records
            .iter()
            .map(|record| record.level)
            .collect::<Vec<_>>(),
        vec![
            HostLogLevel::Info,
            HostLogLevel::Debug,
            HostLogLevel::Info,
            HostLogLevel::Warn,
            HostLogLevel::Error,
        ]
    );
    assert_eq!(records[1].message, "debug message");
    assert_eq!(
        records[1].fields,
        BTreeMap::from([
            ("count".to_owned(), HostValue::Integer(2)),
            (
                "nested".to_owned(),
                HostValue::map([("ratio".to_owned(), HostValue::Float(1.5))])
            ),
        ])
    );
    assert_eq!(records[2].message, "info message");
    assert!(records[2].fields.is_empty());
    assert_eq!(records[3].message, "warn message");
    assert!(records[3].fields.is_empty());
    assert_eq!(records[4].message, "error message");
    assert_eq!(
        records[4].fields.get("app"),
        Some(&HostValue::String("spoof.app".to_owned()))
    );
    assert_eq!(
        records[4].fields.get("instance"),
        Some(&HostValue::String("spoof.instance".to_owned()))
    );
    assert_eq!(
        records[4].fields.get("run"),
        Some(&HostValue::String("spoof.run".to_owned()))
    );
    assert_eq!(
        records[4].fields.get("plugin"),
        Some(&HostValue::String("spoof.plugin".to_owned()))
    );
    assert_eq!(
        records[4].fields.get("secret"),
        Some(&HostValue::String("field-value".to_owned()))
    );

    for record in &records[1..] {
        assert_eq!(record.app_id.as_deref(), Some(APP_ID));
        assert_eq!(record.instance_id.as_deref(), Some(instance.as_str()));
        assert_eq!(record.plugin_id.as_deref(), Some(APP_ID));
        assert_eq!(record.run_id.as_deref(), Some(outcome.run().as_str()));
    }

    assert_eq!(runtime.log_record_count(), 5);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn every_live_lua_callback_kind_can_log_with_its_rust_context() {
    let runtime = Runtime::without_provider();
    let app = package(APP_ID, CALLBACK_APP).provide("log.service");
    let instance = start_app(&runtime, app);

    let initial = expect_ok(runtime.ui_snapshot(&instance));
    assert_eq!(initial.revision(), 1);
    let token = first_action_token(initial.views()[0].tree());
    expect_ok(block_on(runtime.dispatch_ui_action(UiActionRequest::new(
        token,
        string_input(&[("value", HostValue::String("go".to_owned()))]),
    ))));

    let outcome = expect_ok(block_on(runtime.run(
        &instance,
        "command_log",
        HostValue::Null,
    )));
    let command_run = outcome.run().clone();
    let report = expect_ok(block_on(runtime.invoke_backend_hook(
        &instance,
        BackendHookRequest::new("log.hook", BackendHookMode::Observe, HostValue::Null),
    )));
    assert_eq!(report.invoked(), 1);
    let _value = expect_ok(block_on(runtime.call_service(
        &instance,
        "log.service",
        HostValue::Null,
    )));

    let receipt = expect_ok(block_on(runtime.run(
        &instance,
        "submit_job",
        string_input(&[("value", HostValue::Integer(7))]),
    )));
    let job_id_text = string_field(receipt.value(), "job_id");
    let digits = job_id_text
        .strip_prefix("job:")
        .unwrap_or_else(|| panic!("job id `{job_id_text}` is not prefixed"));
    let job_id = match JobId::new(
        digits
            .parse()
            .unwrap_or_else(|error| panic!("job id `{job_id_text}` is not numeric: {error}")),
    ) {
        Some(id) => id,
        None => panic!("job id `{job_id_text}` must be non-zero"),
    };
    let job = expect_ok(block_on(runtime.wait_job(&job_id)));
    assert_eq!(job.state().as_str(), "succeeded");

    let records = runtime.log_records();
    let entry = find_message(&records, "callback entry");
    let view = find_message(&records, "view render");
    let action = find_message(&records, "action click");
    let command = find_message(&records, "command log");
    let service = find_message(&records, "service call");
    let hook = find_message(&records, "hook observe");
    let job_record = find_message(&records, "job work");

    assert_eq!(entry.level, HostLogLevel::Info);
    assert_eq!(view.level, HostLogLevel::Debug);
    assert_eq!(action.level, HostLogLevel::Info);
    assert_eq!(command.level, HostLogLevel::Info);
    assert_eq!(service.level, HostLogLevel::Info);
    assert_eq!(hook.level, HostLogLevel::Warn);
    assert_eq!(job_record.level, HostLogLevel::Error);
    assert_eq!(
        action.fields.get("value"),
        Some(&HostValue::String("go".to_owned()))
    );
    assert_eq!(job_record.fields.get("value"), Some(&HostValue::Integer(7)));
    assert_eq!(
        job_record.fields.get("source"),
        Some(&HostValue::String("job".to_owned()))
    );

    for record in [entry, view, action, service, hook, job_record] {
        assert_eq!(record.app_id.as_deref(), Some(APP_ID));
        assert_eq!(record.instance_id.as_deref(), Some(instance.as_str()));
        assert_eq!(record.plugin_id.as_deref(), Some(APP_ID));
        assert_eq!(record.run_id, None);
    }
    assert_eq!(command.run_id.as_deref(), Some(command_run.as_str()));

    let mut sequences = record_sequences(&records);
    sequences.sort_unstable();
    assert_eq!(sequences, (1..=records.len() as u64).collect::<Vec<_>>());
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn a_full_sink_rejects_new_records_and_drain_or_clear_frees_capacity() {
    let runtime = expect_ok(Runtime::without_provider_with_log_capacity(2));
    assert_eq!(runtime.log_capacity(), 2);
    let instance = start_app(&runtime, package(APP_ID, CAPACITY_APP));

    let outcome = expect_ok(block_on(runtime.run(
        &instance,
        "emit",
        string_input(&[
            ("first", HostValue::String("first".to_owned())),
            ("second", HostValue::String("second".to_owned())),
            (
                "third",
                HostValue::String("third-secret-message".to_owned()),
            ),
            ("secret", HostValue::String("credential-value".to_owned())),
        ]),
    )));
    let map = outcome.value();
    assert!(bool_field(map, "first_ok"));
    assert!(bool_field(map, "second_ok"));
    assert!(!bool_field(map, "third_ok"));
    let full_error = string_field(map, "third_error");
    assert!(
        full_error.contains("QUEUE_FULL"),
        "full sink must report QUEUE_FULL: {full_error}"
    );
    assert!(full_error.contains("LOG_FULL"));
    assert!(
        !full_error.contains("third-secret-message") && !full_error.contains("credential-value"),
        "full-sink error leaked record content: {full_error}"
    );

    let records = runtime.log_records();
    assert_eq!(record_sequences(&records), vec![1, 2]);
    assert_eq!(records[0].message, "first");
    assert_eq!(records[1].message, "second");
    assert_eq!(runtime.log_record_count(), 2);
    assert_eq!(runtime.log_records_after(0, 1).len(), 1);
    assert_eq!(runtime.log_records_after(0, 1)[0].sequence, 1);
    assert_eq!(runtime.log_records_after(1, 10)[0].sequence, 2);
    assert!(runtime.log_records_after(2, 10).is_empty());
    assert!(runtime.log_records_after(0, 0).is_empty());

    let drained = runtime.drain_log_records();
    assert_eq!(record_sequences(&drained), vec![1, 2]);
    assert_eq!(runtime.log_record_count(), 0);
    assert_eq!(runtime.drain_log_records(), Vec::new());

    let outcome = expect_ok(block_on(runtime.run(
        &instance,
        "emit",
        string_input(&[
            ("first", HostValue::String("third".to_owned())),
            ("second", HostValue::String("fourth".to_owned())),
            ("third", HostValue::String("fifth".to_owned())),
            ("secret", HostValue::String("value".to_owned())),
        ]),
    )));
    let map = outcome.value();
    assert!(bool_field(map, "first_ok"));
    assert!(bool_field(map, "second_ok"));
    assert!(!bool_field(map, "third_ok"));
    let records = runtime.log_records();
    assert_eq!(record_sequences(&records), vec![3, 4]);
    assert_eq!(records[0].message, "third");
    assert_eq!(records[1].message, "fourth");

    assert_eq!(runtime.clear_log_records(), 2);
    assert_eq!(runtime.log_record_count(), 0);
    assert_eq!(runtime.clear_log_records(), 0);

    let outcome = expect_ok(block_on(runtime.run(
        &instance,
        "emit",
        string_input(&[
            ("first", HostValue::String("sixth".to_owned())),
            ("second", HostValue::String("seventh".to_owned())),
            ("third", HostValue::String("eighth".to_owned())),
            ("secret", HostValue::String("value".to_owned())),
        ]),
    )));
    let map = outcome.value();
    assert!(bool_field(map, "first_ok"));
    assert!(bool_field(map, "second_ok"));
    assert!(!bool_field(map, "third_ok"));
    let records = runtime.log_records();
    assert_eq!(record_sequences(&records), vec![5, 6]);
    assert_eq!(records[0].message, "sixth");
    assert_eq!(records[1].message, "seventh");
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn log_sink_capacity_must_be_greater_than_zero() {
    let error = match Runtime::without_provider_with_log_capacity(0) {
        Ok(_) => panic!("a zero log sink capacity must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);

    let error = match Runtime::with_log_capacity(scripted_provider(), 0) {
        Ok(_) => panic!("a zero log sink capacity must be rejected with a provider"),
        Err(error) => error,
    };
    assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);

    let configured = expect_ok(Runtime::with_log_capacity(scripted_provider(), 3));
    assert_eq!(configured.log_capacity(), 3);
}

#[test]
fn invalid_and_oversized_log_records_are_rejected_before_the_sink() {
    let runtime = expect_ok(Runtime::with_lua_limits(
        scripted_provider(),
        RealmLimits {
            value_limits: ValueLimits::new(2, 2, 1024),
            ..RealmLimits::default()
        },
    ));
    let instance = start_app(&runtime, package(APP_ID, LIMITED_APP));
    let cases = [
        ("msg", "VALUE_LIMIT_EXCEEDED", "aaaaaaaaaa"),
        ("many", "VALUE_LIMIT_EXCEEDED", "secret"),
        ("deep", "VALUE_LIMIT_EXCEEDED", "secret"),
        ("long", "VALUE_LIMIT_EXCEEDED", "bbbbbbbbbb"),
        ("nan", "VALUE_INVALID", ""),
        ("fn", "VALUE_INVALID", ""),
    ];
    for (case, expected_code, forbidden) in cases {
        let outcome = expect_ok(block_on(runtime.run(
            &instance,
            "invalid",
            string_input(&[("case", HostValue::String(case.to_owned()))]),
        )));
        let value = outcome.value();
        assert!(!bool_field(value, "ok"), "`{case}` must be rejected");
        let error = string_field(value, "error");
        assert!(error.contains(expected_code), "`{case}` code lost: {error}");
        assert!(
            forbidden.is_empty() || !error.contains(forbidden),
            "`{case}` error leaked content: {error}"
        );
        assert_eq!(runtime.log_record_count(), 0, "`{case}` wrote a record");
    }

    let outcome = expect_ok(block_on(runtime.run(
        &instance,
        "invalid",
        string_input(&[("case", HostValue::String("ok".to_owned()))]),
    )));
    let value = outcome.value();
    assert!(bool_field(value, "ok"), "valid log must be accepted");
    assert_eq!(string_field(value, "error"), "");

    let records = runtime.log_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].sequence, 1);
    assert_eq!(records[0].message, "ok");
    assert_eq!(
        records[0].fields,
        BTreeMap::from([("tag".to_owned(), HostValue::String("x".to_owned()))])
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn log_records_are_not_durable_event_log_entries() {
    let runtime = Runtime::without_provider();
    let instance = start_app(
        &runtime,
        package(APP_ID, DURABLE_APP).provide("log.service"),
    );
    let _served = expect_ok(block_on(runtime.call_service(
        &instance,
        "log.service",
        HostValue::Null,
    )));
    assert_eq!(runtime.log_record_count(), 2);
    assert!(
        runtime.list_event_streams(&instance).is_empty(),
        "log records must not create durable EventLog streams"
    );

    let stream = expect_ok(EventStreamId::new("explicit"));
    let entry = expect_ok(runtime.append_event(
        &instance,
        &stream,
        EventLogKind::Message(MessageEvent::new(HostValue::String("durable".to_owned()))),
    ));
    assert_eq!(entry.sequence().get(), 1);
    let streams = runtime.list_event_streams(&instance);
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].stream_id(), &stream);
    assert_eq!(runtime.log_record_count(), 2);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn log_records_remain_readable_after_instance_stop_and_sequence_never_reuses() {
    let runtime = Runtime::without_provider();
    let instance = start_app(&runtime, package(APP_ID, LEVELS_APP));
    let outcome = expect_ok(block_on(runtime.run(&instance, "emit", HostValue::Null)));
    assert!(bool_field(outcome.value(), "ok"));
    let before_stop = runtime.log_records();
    assert_eq!(record_sequences(&before_stop), vec![1, 2, 3, 4, 5]);

    expect_ok(block_on(runtime.stop_app(&instance)));
    let after_stop = runtime.log_records();
    assert_eq!(after_stop, before_stop);
    assert_eq!(runtime.log_record_count(), 5);
    assert_eq!(runtime.log_records_after(3, 10), before_stop[3..].to_vec());

    let second = start_app(&runtime, package("lua.log.app.second", LEVELS_APP));
    let records = runtime.log_records();
    assert_eq!(records.len(), 6);
    assert_eq!(records[5].sequence, 6);
    assert_eq!(records[5].message, "entry loading");
    assert_eq!(records[5].app_id.as_deref(), Some("lua.log.app.second"));
    assert_eq!(records[5].instance_id.as_deref(), Some(second.as_str()));
    expect_ok(block_on(runtime.stop_app(&second)));
}

#[test]
fn a_private_plugin_logs_with_its_own_plugin_identity() {
    let runtime = Runtime::without_provider();
    let app = package("lua.log.plugin.app", PLUGIN_APP_SOURCE);
    let plugin = package("lua.log.plugin", PLUGIN_SOURCE).provide("log.plugin.service");
    let instance = expect_ok(block_on(runtime.start_app(app, vec![plugin])));
    let _served = expect_ok(block_on(runtime.call_service(
        &instance,
        "log.plugin.service",
        HostValue::Null,
    )));
    let records = runtime.log_records();
    assert_eq!(records.len(), 2);
    let entry = find_message(&records, "plugin entry");
    let service = find_message(&records, "plugin service");
    assert_eq!(entry.level, HostLogLevel::Info);
    assert_eq!(service.level, HostLogLevel::Warn);
    assert_eq!(entry.app_id.as_deref(), Some("lua.log.plugin.app"));
    assert_eq!(entry.instance_id.as_deref(), Some(instance.as_str()));
    assert_eq!(entry.plugin_id.as_deref(), Some("lua.log.plugin"));
    assert_eq!(entry.run_id, None);
    assert_eq!(service.app_id.as_deref(), Some("lua.log.plugin.app"));
    assert_eq!(service.instance_id.as_deref(), Some(instance.as_str()));
    assert_eq!(service.plugin_id.as_deref(), Some("lua.log.plugin"));
    assert_eq!(service.run_id, None);
    expect_ok(block_on(runtime.stop_app(&instance)));
}

fn wait_entered(entered: &Receiver<()>) {
    match entered.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the scripted provider was never entered"),
        Err(RecvTimeoutError::Disconnected) => panic!("the provider entry signal disconnected"),
    }
}

#[test]
fn a_cancelled_run_rejects_later_log_calls_without_writing_records() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "answer"))
        .with_gate(gate.clone())
        .with_entry_signal(entered_tx);
    let runtime = Runtime::new(Provider::new(Arc::new(generator)));
    let instance = start_app(&runtime, package("lua.log.cancel.app", CANCELLED_RUN_APP));
    let handle = expect_ok(runtime.start_run(&instance, "generate_then_log", HostValue::Null));
    let run_id = handle.id().clone();
    wait_entered(&entered_rx);
    assert!(runtime.cancel_run(&run_id));
    gate.open();
    let error = match block_on(handle.wait()) {
        Ok(_) => panic!("a cancelled run must not publish a result"),
        Err(error) => error,
    };
    assert_eq!(error.code(), RuntimeErrorCode::RunCancelled);
    assert_eq!(runtime.log_record_count(), 0);
    assert!(runtime.log_records().is_empty());
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn concurrent_logging_keeps_accepted_records_complete_and_unbounded_by_lost_writes() {
    let runtime = Runtime::without_provider();
    let handle: RuntimeHandle = runtime.handle();
    let workers = 4usize;
    let per_worker = 20i64;
    let mut instances = Vec::new();
    for worker in 0..workers {
        let id = format!("lua.log.concurrent.{worker}");
        instances.push(start_app(&runtime, package(&id, BURST_SOURCE)));
    }
    let barrier = Arc::new(Barrier::new(workers));
    let outcomes = Mutex::new(Vec::new());
    let errors = Mutex::new(Vec::new());
    thread::scope(|scope| {
        let mut threads = Vec::new();
        for (worker, instance) in instances.iter().enumerate() {
            let handle = handle.clone();
            let barrier = Arc::clone(&barrier);
            let instance = instance.clone();
            let outcomes = &outcomes;
            let errors = &errors;
            threads.push(scope.spawn(move || {
                barrier.wait();
                let input = string_input(&[
                    ("tag", HostValue::String(worker.to_string())),
                    ("count", HostValue::Integer(per_worker)),
                ]);
                match block_on(handle.run(&instance, "burst", input)) {
                    Ok(outcome) => lock(outcomes).push(outcome.value().clone()),
                    Err(error) => lock(errors).push(error.to_string()),
                }
            }));
        }
        for thread in threads {
            match thread.join() {
                Ok(()) => {}
                Err(_) => panic!("concurrent log worker panicked"),
            }
        }
    });
    assert!(
        lock(&errors).is_empty(),
        "worker errors: {:?}",
        lock(&errors)
    );
    let outcomes = lock(&outcomes);
    assert_eq!(outcomes.len(), workers);
    let mut total_accepted = 0i64;
    for outcome in outcomes.iter() {
        assert_eq!(outcome.get("rejected"), Some(&HostValue::Integer(0)));
        total_accepted += outcome
            .get("accepted")
            .and_then(HostValue::as_i64)
            .unwrap_or(0);
    }
    assert_eq!(total_accepted, (workers as i64) * per_worker);

    let records = runtime.log_records();
    assert_eq!(records.len(), workers * per_worker as usize);
    let sequences: BTreeSet<u64> = records.iter().map(|record| record.sequence).collect();
    assert_eq!(sequences.len(), records.len());
    assert_eq!(
        sequences.into_iter().collect::<Vec<_>>(),
        (1..=records.len() as u64).collect::<Vec<_>>()
    );
    let mut seen = BTreeSet::new();
    for record in &records {
        let tag = record
            .fields
            .get("tag")
            .and_then(HostValue::as_str)
            .unwrap_or_else(|| panic!("record lost tag field: {record:?}"));
        let index = record
            .fields
            .get("index")
            .and_then(HostValue::as_i64)
            .unwrap_or_else(|| panic!("record lost index field: {record:?}"));
        assert_eq!(record.message, format!("burst-{tag}-{index}"));
        assert_eq!(
            record.app_id.as_deref(),
            Some(format!("lua.log.concurrent.{tag}").as_str())
        );
        assert!(
            instances
                .iter()
                .any(|instance| record.instance_id.as_deref() == Some(instance.as_str())),
            "record lost its instance identity: {record:?}"
        );
        assert_eq!(
            record.fields.get("nested"),
            Some(&HostValue::map([(
                "marker".to_owned(),
                HostValue::String("intact".to_owned())
            )]))
        );
        assert!(
            seen.insert((tag.to_owned(), index)),
            "duplicate concurrent log record for tag {tag} index {index}"
        );
    }
    for worker in 0..workers {
        for index in 1..=per_worker {
            assert!(
                seen.contains(&(worker.to_string(), index)),
                "missing concurrent log record for worker {worker} index {index}"
            );
        }
    }
    for instance in &instances {
        expect_ok(block_on(runtime.stop_app(instance)));
    }
}

#[test]
fn a_concurrent_log_burst_stays_bounded_and_rejects_excess_records() {
    let capacity = 32usize;
    let runtime = expect_ok(Runtime::without_provider_with_log_capacity(capacity));
    let handle = runtime.handle();
    let workers = 4usize;
    let per_worker = 20i64;
    let mut instances = Vec::new();
    for worker in 0..workers {
        let id = format!("lua.log.bounded.{worker}");
        instances.push(start_app(&runtime, package(&id, BURST_SOURCE)));
    }
    let barrier = Arc::new(Barrier::new(workers));
    let outcomes = Mutex::new(Vec::new());
    let errors = Mutex::new(Vec::new());
    thread::scope(|scope| {
        let mut threads = Vec::new();
        for (worker, instance) in instances.iter().enumerate() {
            let handle = handle.clone();
            let barrier = Arc::clone(&barrier);
            let instance = instance.clone();
            let outcomes = &outcomes;
            let errors = &errors;
            threads.push(scope.spawn(move || {
                barrier.wait();
                let input = string_input(&[
                    ("tag", HostValue::String(worker.to_string())),
                    ("count", HostValue::Integer(per_worker)),
                ]);
                match block_on(handle.run(&instance, "burst", input)) {
                    Ok(outcome) => lock(outcomes).push(outcome.value().clone()),
                    Err(error) => lock(errors).push(error.to_string()),
                }
            }));
        }
        for thread in threads {
            match thread.join() {
                Ok(()) => {}
                Err(_) => panic!("concurrent log worker panicked"),
            }
        }
    });
    assert!(
        lock(&errors).is_empty(),
        "worker errors: {:?}",
        lock(&errors)
    );
    let outcomes = lock(&outcomes);
    let mut total_accepted = 0i64;
    let mut total_rejected = 0i64;
    let mut has_full_error = false;
    for outcome in outcomes.iter() {
        total_accepted += outcome
            .get("accepted")
            .and_then(HostValue::as_i64)
            .unwrap_or(0);
        total_rejected += outcome
            .get("rejected")
            .and_then(HostValue::as_i64)
            .unwrap_or(0);
        let last_error = outcome
            .get("last_error")
            .and_then(HostValue::as_str)
            .unwrap_or("");
        has_full_error |= last_error.contains("QUEUE_FULL") && last_error.contains("LOG_FULL");
    }
    assert_eq!(total_accepted, capacity as i64);
    assert_eq!(
        total_rejected,
        (workers as i64) * per_worker - capacity as i64
    );
    assert!(has_full_error, "a rejected burst must observe QUEUE_FULL");

    assert_eq!(runtime.log_record_count(), capacity);
    let records = runtime.log_records();
    assert_eq!(records.len(), capacity);
    let sequences: BTreeSet<u64> = records.iter().map(|record| record.sequence).collect();
    assert_eq!(sequences.len(), records.len());
    assert_eq!(
        sequences.into_iter().collect::<Vec<_>>(),
        (1..=capacity as u64).collect::<Vec<_>>()
    );
    for record in &records {
        let tag = record
            .fields
            .get("tag")
            .and_then(HostValue::as_str)
            .unwrap_or_else(|| panic!("record lost tag field: {record:?}"));
        let index = record
            .fields
            .get("index")
            .and_then(HostValue::as_i64)
            .unwrap_or_else(|| panic!("record lost index field: {record:?}"));
        assert_eq!(record.message, format!("burst-{tag}-{index}"));
        assert_eq!(
            record.app_id.as_deref(),
            Some(format!("lua.log.bounded.{tag}").as_str())
        );
    }
    for instance in &instances {
        expect_ok(block_on(runtime.stop_app(instance)));
    }
}
