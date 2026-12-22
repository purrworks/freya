//! Security contract tests for caller-principal propagation through Lua
//! service calls and activation-generation fencing during hot reload.
//!
//! These tests drive the public runtime API over real Lua packages, real
//! capability adapters and recording backends. They assert the rules the
//! reviewed authority model exists to preserve:
//!
//! - a delegated service callback evaluates host capability checks and
//!   rechecks against the original Rust-owned caller subject, so a provider's
//!   own broader grants never widen a low-privilege caller;
//! - a caller's own host-approved grants authorize delegated and nested
//!   service work, and caller revocation or reload rejects the delegated
//!   operation before any backend or tool runs;
//! - staged reload entry loads cannot borrow the serving generation's
//!   capability grants, and an in-flight old-generation callback is rejected
//!   after publication before it can act with the new generation's grants;
//! - a failed reload's rejected package cannot perform host operations while
//!   the old generation keeps serving with its existing grants.

mod common;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use freya_capabilities::{
    FileStorageBackend, NetworkAdapter, NetworkError, NetworkLimits, NetworkRequest,
    NetworkResponse, NetworkTransport, NetworkTransportCall, ProcessAdapter, ProcessError,
    ProcessLimits, ProcessOutput, ProcessPlan, ProcessPolicy, ProcessRunner, ScriptedGate,
    ScriptedGenerator, StorageAccess, StorageBackend, StorageEntry, StorageError, StorageLimits,
    StorageScope as BackendStorageScope,
};
use freya_runtime::{
    AppInstanceId, CallContext, Cancellation, CapabilityBackends, CapabilityDeclaration,
    CapabilityGrant, CapabilityRequest, HostValue, InteractionKind, InteractionPrompt, LuaPackage,
    NetworkHost, PackageSource, Runtime, RuntimeErrorCode, RuntimeHandle, StorageScope,
};
use purr_kit::inference::Provider;

use common::{block_on, expect_ok as common_expect_ok};

const SERVICE_APP_ID: &str = "test.service.identity.app";
const OUTER_ID: &str = "test.service.outer.provider";
const INNER_ID: &str = "test.service.inner.provider";
const TOOLS_ID: &str = "test.fencing.tools";
const TOOL_COUNT_SERVICE: &str = "test.fencing.tool.count";
const FENCING_APP_ID: &str = "test.fencing.app";
const NETWORK_HOST: &str = "api.example.com";

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, label: &str) -> T {
    common_expect_ok(result.map_err(|error| format!("{label}: {error}")))
}

fn expect_err<T, E: fmt::Display>(result: Result<T, E>, label: &str) -> E {
    match result {
        Ok(_) => panic!("{label}: expected an error"),
        Err(error) => error,
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-service-security-{label}-{}-{counter}",
            std::process::id()
        ));
        expect_ok(fs::create_dir_all(&path), "create test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct CountingStorage {
    inner: FileStorageBackend,
    issues: AtomicUsize,
    reads: AtomicUsize,
    writes: AtomicUsize,
}

impl CountingStorage {
    fn open(root: &Path) -> Self {
        let inner = match FileStorageBackend::open(root, StorageLimits::default()) {
            Ok(inner) => inner,
            Err(error) => panic!("open storage backend: {error}"),
        };
        Self {
            inner,
            issues: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        }
    }

    fn counts(&self) -> (usize, usize, usize) {
        (
            self.issues.load(Ordering::SeqCst),
            self.reads.load(Ordering::SeqCst),
            self.writes.load(Ordering::SeqCst),
        )
    }
}

impl StorageBackend for CountingStorage {
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        scope: BackendStorageScope,
    ) -> Result<StorageAccess, StorageError> {
        let _ = self.issues.fetch_add(1, Ordering::SeqCst);
        self.inner.issue_access(app_id, instance_id, scope)
    }

    fn revoke_access(&self, access: &StorageAccess) -> bool {
        self.inner.revoke_access(access)
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, StorageError> {
        self.inner.stop_instance(app_id, instance_id)
    }

    fn read(&self, access: &StorageAccess, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let _ = self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read(access, key)
    }

    fn write(&self, access: &StorageAccess, key: &str, value: &[u8]) -> Result<(), StorageError> {
        let _ = self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.write(access, key, value)
    }

    fn delete(&self, access: &StorageAccess, key: &str) -> Result<bool, StorageError> {
        self.inner.delete(access, key)
    }

    fn exists(&self, access: &StorageAccess, key: &str) -> Result<bool, StorageError> {
        self.inner.exists(access, key)
    }

    fn list(
        &self,
        access: &StorageAccess,
        prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StorageEntry>, StorageError> {
        self.inner.list(access, prefix, limit)
    }
}

#[derive(Default)]
struct CountingTransport {
    sends: AtomicUsize,
}

#[async_trait::async_trait]
impl NetworkTransport for CountingTransport {
    fn enforces_timeouts(&self) -> bool {
        true
    }

    async fn send(
        &self,
        _request: NetworkRequest,
        _call: NetworkTransportCall,
    ) -> Result<NetworkResponse, NetworkError> {
        let _ = self.sends.fetch_add(1, Ordering::SeqCst);
        Ok(NetworkResponse::new(b"ok".to_vec()))
    }
}

#[derive(Default)]
struct CountingRunner {
    runs: AtomicUsize,
}

impl ProcessRunner for CountingRunner {
    fn run(&self, _plan: &ProcessPlan) -> Result<ProcessOutput, ProcessError> {
        let _ = self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(ProcessOutput::new(
            b"out".to_vec(),
            Vec::new(),
            Some(0),
            true,
        ))
    }
}

struct TestEnvironment {
    runtime: Runtime,
    storage: Arc<CountingStorage>,
    transport: Arc<CountingTransport>,
    runner: Arc<CountingRunner>,
    _root: TempRoot,
}

fn build_environment(label: &str) -> TestEnvironment {
    let generator = expect_ok(
        ScriptedGenerator::with_text("scripted/model", "static"),
        "build scripted generator",
    );
    build_environment_with_provider(label, Provider::new(Arc::new(generator)))
}

fn build_environment_with_provider(label: &str, provider: Provider) -> TestEnvironment {
    let root = TempRoot::new(label);
    let storage_root = root.path().join("storage");
    expect_ok(fs::create_dir_all(&storage_root), "create storage root");
    let storage = Arc::new(CountingStorage::open(&storage_root));
    let transport = Arc::new(CountingTransport::default());
    let network = match NetworkAdapter::with_transport(
        NetworkLimits::default(),
        Arc::clone(&transport) as Arc<dyn NetworkTransport>,
    ) {
        Ok(adapter) => adapter,
        Err(error) => panic!("build network adapter: {error}"),
    };
    let runner = Arc::new(CountingRunner::default());
    let work = root.path().join("work");
    expect_ok(
        fs::create_dir_all(&work),
        "create process working directory",
    );
    let policy = match ProcessPolicy::new(ProcessLimits::default()) {
        Ok(policy) => policy,
        Err(error) => panic!("build process policy: {error}"),
    };
    let policy = match policy.with_executable("tool.echo", root.path().join("bin/tool-echo")) {
        Ok(policy) => policy,
        Err(error) => panic!("add process executable: {error}"),
    };
    let policy = match policy.with_working_directory(work) {
        Ok(policy) => policy,
        Err(error) => panic!("set process working directory: {error}"),
    };
    let process_runner: Arc<dyn ProcessRunner> = Arc::clone(&runner) as Arc<dyn ProcessRunner>;
    let process = match ProcessAdapter::with_runner(policy, process_runner) {
        Ok(adapter) => adapter,
        Err(error) => panic!("build process adapter: {error}"),
    };
    let backends = CapabilityBackends::new()
        .with_storage(Arc::clone(&storage) as Arc<dyn StorageBackend>)
        .with_network(Arc::new(network))
        .with_process(Arc::new(process));
    let runtime = Runtime::with_capability_backends(provider, backends);
    TestEnvironment {
        runtime,
        storage,
        transport,
        runner,
        _root: root,
    }
}

const TOOL_PLUGIN_SOURCE: &str = r#"
local calls = 0
freya.context.register_service("test.fencing.tool.count", function()
    return { calls = calls }
end)
freya.tools.register({
    name = "probe_tool",
    description = "Fencing probe tool",
    input_schema = { type = "object" }
}, function(arguments)
    calls = calls + 1
    return { ran = true }
end)
"#;

fn tools_package() -> LuaPackage {
    LuaPackage::new(TOOLS_ID, "1.0.0")
        .provide(TOOL_COUNT_SERVICE)
        .with_source(PackageSource::inline(
            TOOL_PLUGIN_SOURCE,
            "@test.fencing.tools/init.lua",
        ))
}

const SERVICE_APP_SOURCE: &str = r#"
freya.app.command("call", function(input)
    local service = input.service or "test.service.outer"
    local ok, reply = pcall(function()
        return freya.services.call(service, input.payload)
    end)
    if not ok then
        return { ok = false, error = tostring(reply) }
    end
    return reply
end)
"#;

const OUTER_SOURCE: &str = r#"
local function run(op)
    if op == "storage" then
        freya.storage.app.set("service-key", "written")
        return freya.storage.app.get("service-key")
    elseif op == "network" then
        return freya.network.request({ host = "api.example.com", payload = "ping" })
    elseif op == "process" then
        local output = freya.process.run({ program = "tool.echo" })
        return output.stdout
    elseif op == "tool" then
        return freya.tools.invoke("probe_tool", {})
    end
    error("unknown operation")
end
freya.context.register_service("test.service.outer", function(input)
    local ok, result = pcall(function()
        if input.op == "nested" then
            local reply = freya.services.call("test.service.inner", { op = input.inner_op })
            if type(reply) ~= "table" then
                error("the inner service returned a malformed reply")
            end
            if reply.ok ~= true then
                error(reply.error or "the inner service rejected the request")
            end
            return reply.value
        end
        return run(input.op)
    end)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end)
"#;

const INNER_SOURCE: &str = r#"
local function run(op)
    if op == "storage" then
        freya.storage.app.set("service-key", "written")
        return freya.storage.app.get("service-key")
    elseif op == "network" then
        return freya.network.request({ host = "api.example.com", payload = "ping" })
    elseif op == "process" then
        local output = freya.process.run({ program = "tool.echo" })
        return output.stdout
    elseif op == "tool" then
        return freya.tools.invoke("probe_tool", {})
    end
    error("unknown operation")
end
freya.context.register_service("test.service.inner", function(input)
    local ok, result = pcall(function()
        return run(input.op)
    end)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end)
"#;

fn service_app_package() -> LuaPackage {
    LuaPackage::new(SERVICE_APP_ID, "1.0.0")
        .require("test.service.outer")
        .require("test.service.inner")
        .with_source(PackageSource::inline(
            SERVICE_APP_SOURCE,
            "@test.service.identity.app/init.lua",
        ))
}

fn outer_package() -> LuaPackage {
    LuaPackage::new(OUTER_ID, "1.0.0")
        .provide("test.service.outer")
        .require("test.service.inner")
        .with_source(PackageSource::inline(
            OUTER_SOURCE,
            "@test.service.outer.provider/init.lua",
        ))
}

fn inner_package() -> LuaPackage {
    LuaPackage::new(INNER_ID, "1.0.0")
        .provide("test.service.inner")
        .with_source(PackageSource::inline(
            INNER_SOURCE,
            "@test.service.inner.provider/init.lua",
        ))
}

fn start_service_app(runtime: &Runtime) -> AppInstanceId {
    expect_ok(
        block_on(runtime.start_app(
            service_app_package(),
            vec![tools_package(), outer_package(), inner_package()],
        )),
        "start service identity app",
    )
}

fn runtime_host() -> NetworkHost {
    match NetworkHost::new(NETWORK_HOST) {
        Ok(host) => host,
        Err(error) => panic!("valid test host: {error}"),
    }
}

fn grant_all(runtime: &RuntimeHandle, instance: &AppInstanceId, plugin: &str) {
    let _subject = expect_ok(
        runtime.declare_plugin_capabilities(
            instance,
            plugin,
            CapabilityDeclaration::new([
                CapabilityRequest::Storage(StorageScope::App),
                CapabilityRequest::Network(runtime_host()),
                CapabilityRequest::Process,
                CapabilityRequest::ToolCall,
            ]),
        ),
        "declare all capabilities",
    );
    let _grants = expect_ok(
        runtime.approve_plugin_capabilities(
            instance,
            plugin,
            [
                CapabilityGrant::Storage(StorageScope::App),
                CapabilityGrant::Network(runtime_host()),
                CapabilityGrant::Process,
                CapabilityGrant::ToolCall,
            ],
        ),
        "approve all capabilities",
    );
}

fn call_payload(op: &str, inner_op: Option<&str>) -> HostValue {
    let mut payload = BTreeMap::new();
    let _previous = payload.insert("op".to_owned(), HostValue::String(op.to_owned()));
    if let Some(inner_op) = inner_op {
        let _previous = payload.insert(
            "inner_op".to_owned(),
            HostValue::String(inner_op.to_owned()),
        );
    }
    HostValue::Map(payload)
}

fn call_service_command(
    runtime: &Runtime,
    instance: &AppInstanceId,
    service: &str,
    op: &str,
    inner_op: Option<&str>,
) -> HostValue {
    let input = HostValue::map([
        ("service".to_owned(), HostValue::String(service.to_owned())),
        ("payload".to_owned(), call_payload(op, inner_op)),
    ]);
    let outcome = expect_ok(
        block_on(runtime.run(instance, "call", input)),
        "run call command",
    );
    outcome.value().clone()
}

fn reply_error(reply: &HostValue) -> String {
    reply
        .get("error")
        .and_then(HostValue::as_str)
        .unwrap_or("")
        .to_owned()
}

fn reply_ok(reply: &HostValue) -> bool {
    matches!(reply.get("ok"), Some(HostValue::Bool(true)))
}

fn tool_call_count(runtime: &Runtime, instance: &AppInstanceId) -> usize {
    let value = expect_ok(
        block_on(runtime.call_service(instance, TOOL_COUNT_SERVICE, HostValue::Null)),
        "query tool call count",
    );
    match value.get("calls").and_then(HostValue::as_i64) {
        Some(count) if count >= 0 => usize::try_from(count).unwrap_or(usize::MAX),
        other => panic!("tool count must be a non-negative integer, got {other:?}"),
    }
}

fn assert_no_backend_activity(yard: &TestEnvironment, instance: &AppInstanceId, label: &str) {
    assert_eq!(
        yard.storage.counts(),
        (0, 0, 0),
        "{label}: storage backend must not be touched"
    );
    assert_eq!(
        yard.transport.sends.load(Ordering::SeqCst),
        0,
        "{label}: network transport must not be called"
    );
    assert_eq!(
        yard.runner.runs.load(Ordering::SeqCst),
        0,
        "{label}: process runner must not be called"
    );
    assert_eq!(
        tool_call_count(&yard.runtime, instance),
        0,
        "{label}: tool callback must not run"
    );
}

#[test]
fn provider_grants_never_widen_a_low_privilege_service_caller() {
    let yard = build_environment("provider-escalation");
    let instance = start_service_app(&yard.runtime);
    let handle = yard.runtime.handle();
    // Give both provider activations every capability; the caller app declares
    // and is approved for nothing.
    grant_all(&handle, &instance, OUTER_ID);
    grant_all(&handle, &instance, INNER_ID);

    for (label, service, op, inner_op) in [
        ("storage", "test.service.outer", "storage", None),
        ("network", "test.service.outer", "network", None),
        ("process", "test.service.outer", "process", None),
        ("tool", "test.service.outer", "tool", None),
        (
            "nested-storage",
            "test.service.outer",
            "nested",
            Some("storage"),
        ),
        (
            "nested-network",
            "test.service.outer",
            "nested",
            Some("network"),
        ),
        (
            "nested-process",
            "test.service.outer",
            "nested",
            Some("process"),
        ),
        ("nested-tool", "test.service.outer", "nested", Some("tool")),
        (
            "direct-inner-storage",
            "test.service.inner",
            "storage",
            None,
        ),
    ] {
        let reply = call_service_command(&yard.runtime, &instance, service, op, inner_op);
        assert!(!reply_ok(&reply), "{label}: {reply:?}");
        let error = reply_error(&reply);
        assert!(
            error.contains("CAPABILITY_UNDECLARED")
                || error.contains("CAPABILITY_DENIED")
                || error.contains("CAPABILITY_REVOKED"),
            "{label}: unexpected error: {error}"
        );
        assert_no_backend_activity(&yard, &instance, label);
    }
    expect_ok(block_on(yard.runtime.stop_app(&instance)), "stop app");
}

#[test]
fn caller_grants_authorize_delegated_and_nested_service_work() {
    let yard = build_environment("caller-grant");
    let instance = start_service_app(&yard.runtime);
    let handle = yard.runtime.handle();
    grant_all(&handle, &instance, SERVICE_APP_ID);

    let storage = call_service_command(
        &yard.runtime,
        &instance,
        "test.service.outer",
        "storage",
        None,
    );
    assert!(reply_ok(&storage), "storage outer: {storage:?}");
    assert_eq!(
        storage.get("value"),
        Some(&HostValue::String("written".to_owned()))
    );
    let network = call_service_command(
        &yard.runtime,
        &instance,
        "test.service.outer",
        "network",
        None,
    );
    assert!(reply_ok(&network), "network outer: {network:?}");
    assert_eq!(
        network.get("value"),
        Some(&HostValue::String("ok".to_owned()))
    );
    let process = call_service_command(
        &yard.runtime,
        &instance,
        "test.service.outer",
        "process",
        None,
    );
    assert!(reply_ok(&process), "process outer: {process:?}");
    assert_eq!(
        process.get("value"),
        Some(&HostValue::String("out".to_owned()))
    );
    let tool = call_service_command(&yard.runtime, &instance, "test.service.outer", "tool", None);
    assert!(reply_ok(&tool), "tool outer: {tool:?}");
    let tool_value = match tool.get("value") {
        Some(HostValue::Map(value)) => value,
        other => panic!("tool result must be a table, got {other:?}"),
    };
    assert_eq!(
        tool_value.get("ran"),
        Some(&HostValue::Bool(true)),
        "the approved caller tool call must execute"
    );

    // Nested service calls through the outer provider preserve the original
    // caller subject for every capability family.
    let nested_storage = call_service_command(
        &yard.runtime,
        &instance,
        "test.service.outer",
        "nested",
        Some("storage"),
    );
    assert!(
        reply_ok(&nested_storage),
        "nested storage: {nested_storage:?}"
    );
    assert_eq!(
        nested_storage.get("value"),
        Some(&HostValue::String("written".to_owned()))
    );
    let nested_network = call_service_command(
        &yard.runtime,
        &instance,
        "test.service.outer",
        "nested",
        Some("network"),
    );
    assert!(
        reply_ok(&nested_network),
        "nested network: {nested_network:?}"
    );
    let nested_process = call_service_command(
        &yard.runtime,
        &instance,
        "test.service.outer",
        "nested",
        Some("process"),
    );
    assert!(
        reply_ok(&nested_process),
        "nested process: {nested_process:?}"
    );
    let nested_tool = call_service_command(
        &yard.runtime,
        &instance,
        "test.service.outer",
        "nested",
        Some("tool"),
    );
    assert!(reply_ok(&nested_tool), "nested tool: {nested_tool:?}");

    assert!(
        yard.storage.counts().0 >= 1,
        "storage access must be issued"
    );
    assert!(yard.storage.counts().2 >= 1, "storage write must run");
    assert!(
        yard.transport.sends.load(Ordering::SeqCst) >= 2,
        "network requests must reach the transport"
    );
    assert!(
        yard.runner.runs.load(Ordering::SeqCst) >= 2,
        "process runs must reach the runner"
    );
    assert!(
        tool_call_count(&yard.runtime, &instance) >= 2,
        "approved tool calls must execute"
    );
    expect_ok(block_on(yard.runtime.stop_app(&instance)), "stop app");
}

#[test]
fn revoked_caller_is_denied_inside_delegated_and_nested_service_callbacks() {
    let yard = build_environment("caller-revoked");
    let instance = start_service_app(&yard.runtime);
    let handle = yard.runtime.handle();
    grant_all(&handle, &instance, SERVICE_APP_ID);
    grant_all(&handle, &instance, OUTER_ID);
    grant_all(&handle, &instance, INNER_ID);

    let before = call_service_command(
        &yard.runtime,
        &instance,
        "test.service.outer",
        "storage",
        None,
    );
    assert!(reply_ok(&before), "pre-revocation storage: {before:?}");
    let storage_before = yard.storage.counts();
    let sends_before = yard.transport.sends.load(Ordering::SeqCst);
    let runs_before = yard.runner.runs.load(Ordering::SeqCst);
    let tools_before = tool_call_count(&yard.runtime, &instance);

    let revoked = expect_ok(
        handle.revoke_plugin_capabilities(&instance, SERVICE_APP_ID),
        "revoke caller capabilities",
    );
    assert!(revoked >= 1);
    for (label, service, op, inner_op) in [
        ("storage", "test.service.outer", "storage", None),
        ("network", "test.service.outer", "network", None),
        ("process", "test.service.outer", "process", None),
        ("tool", "test.service.outer", "tool", None),
        (
            "nested-storage",
            "test.service.outer",
            "nested",
            Some("storage"),
        ),
        ("nested-tool", "test.service.outer", "nested", Some("tool")),
        (
            "direct-inner-storage",
            "test.service.inner",
            "storage",
            None,
        ),
    ] {
        let reply = call_service_command(&yard.runtime, &instance, service, op, inner_op);
        assert!(!reply_ok(&reply), "{label}: {reply:?}");
        let error = reply_error(&reply);
        assert!(
            error.contains("CAPABILITY_REVOKED")
                || error.contains("CAPABILITY_DENIED")
                || error.contains("CAPABILITY_UNDECLARED"),
            "{label}: unexpected error: {error}"
        );
    }
    assert_eq!(yard.storage.counts(), storage_before);
    assert_eq!(yard.transport.sends.load(Ordering::SeqCst), sends_before);
    assert_eq!(yard.runner.runs.load(Ordering::SeqCst), runs_before);
    assert_eq!(tool_call_count(&yard.runtime, &instance), tools_before);
    expect_ok(block_on(yard.runtime.stop_app(&instance)), "stop app");
}

const FENCING_APP_V1: &str = r#"
freya.app.command("write", function()
    freya.storage.app.set("old", "kept")
    return { value = freya.storage.app.get("old") }
end)
freya.app.command("read_staged", function()
    local value = freya.storage.app.get("staged")
    if value == nil then
        return { value = "none" }
    end
    return { value = value }
end)
freya.app.command("gated_write", function()
    local generate_ok, generate_error = pcall(function()
        return freya.llm.generate({ prompt = "hold", model = "scripted/model" })
    end)
    local write_ok, write_error = pcall(function()
        freya.storage.app.set("old", "leak")
    end)
    local job_ok, job_error = pcall(function()
        return freya.jobs.submit({
            label = "stale-job",
            input = {},
            run = function()
                return { stale = true }
            end,
        })
    end)
    return {
        generate_ok = generate_ok,
        generate_error = tostring(generate_error),
        write_ok = write_ok,
        write_error = tostring(write_error),
        job_ok = job_ok,
        job_error = tostring(job_error),
    }
end)
"#;

const BROKEN_RELOAD_SOURCE: &str = r#"
freya.storage.app.set("staged", "leak")
"#;

const PROBE_RELOAD_SOURCE: &str = r#"
local results = {}
local function probe(name, callback)
    local ok, error_message = pcall(callback)
    results[name] = { ok = ok, error = tostring(error_message) }
end
probe("storage", function()
    freya.storage.app.set("staged", "leak")
end)
probe("network", function()
    freya.network.request({ host = "api.example.com", payload = "leak" })
end)
probe("process", function()
    freya.process.run({ program = "tool.echo" })
end)
probe("tool", function()
    freya.tools.invoke("probe_tool", {})
end)
freya.app.command("probe_results", function()
    return results
end)
"#;

const FENCING_APP_V2: &str = r#"
freya.app.command("read_old", function()
    local value = freya.storage.app.get("old")
    if value == nil then
        return { value = "none" }
    end
    return { value = value }
end)
"#;

fn fencing_app(version: &str, source: &str) -> LuaPackage {
    LuaPackage::new(FENCING_APP_ID, version).with_source(PackageSource::inline(
        source,
        format!("@{FENCING_APP_ID}/{version}/init.lua"),
    ))
}

#[test]
fn staged_reload_load_calls_cannot_borrow_old_generation_grants_and_failed_reload_keeps_old_authority(
) {
    let yard = build_environment("reload-load-fencing");
    let instance = expect_ok(
        block_on(
            yard.runtime
                .start_app(fencing_app("1.0.0", FENCING_APP_V1), vec![tools_package()]),
        ),
        "start fencing app",
    );
    let handle = yard.runtime.handle();
    grant_all(&handle, &instance, FENCING_APP_ID);

    // A reload whose staged entry chunk calls a capability fails closed with
    // the old generation's grants never reachable, and the old generation
    // remains serving with its approved authority.
    let broken = fencing_app("2.0.0", BROKEN_RELOAD_SOURCE);
    let error = expect_err(
        block_on(handle.reload_app(&instance, broken)),
        "reload with a load-time storage call",
    );
    assert_eq!(error.code(), RuntimeErrorCode::LuaFailed, "{error}");
    assert!(
        error.message().contains("CAPABILITY_DENIED"),
        "the staged load call must be denied by generation fencing: {error}"
    );
    assert_eq!(yard.storage.counts(), (0, 0, 0));
    let written = expect_ok(
        block_on(yard.runtime.run(&instance, "write", HostValue::Null)),
        "old generation storage write",
    );
    assert_eq!(
        written.value().get("value"),
        Some(&HostValue::String("kept".to_owned())),
        "the old generation must keep its approved storage grant after a failed reload"
    );
    assert_eq!(yard.storage.counts().2, 1);
    let staged = expect_ok(
        block_on(yard.runtime.run(&instance, "read_staged", HostValue::Null)),
        "read staged key",
    );
    assert_eq!(
        staged.value().get("value"),
        Some(&HostValue::String("none".to_owned())),
        "the rejected staged package must not have written through old grants"
    );

    // A successful reload whose entry chunk probes every capability family
    // gets structured capability denials for all of them and no backend or
    // tool side effect.
    let before = yard.storage.counts();
    let probe = fencing_app("3.0.0", PROBE_RELOAD_SOURCE);
    let outcome = expect_ok(
        block_on(handle.reload_app(&instance, probe)),
        "reload probe package",
    );
    assert_eq!(outcome.version().as_str(), "3.0.0");
    let report = expect_ok(
        block_on(
            yard.runtime
                .run(&instance, "probe_results", HostValue::Null),
        ),
        "run probe_results",
    );
    for name in ["storage", "network", "process", "tool"] {
        let entry = report
            .value()
            .get(name)
            .unwrap_or_else(|| panic!("probe report is missing `{name}`: {:?}", report.value()));
        assert_eq!(
            entry.get("ok"),
            Some(&HostValue::Bool(false)),
            "{name} load-time call must be denied: {entry:?}"
        );
        let error = entry
            .get("error")
            .and_then(HostValue::as_str)
            .unwrap_or_default();
        assert!(
            error.contains("CAPABILITY_DENIED")
                || error.contains("CAPABILITY_UNDECLARED")
                || error.contains("CAPABILITY_REVOKED"),
            "{name}: unexpected load-time error: {error}"
        );
    }
    assert_eq!(yard.storage.counts(), before);
    assert_eq!(yard.transport.sends.load(Ordering::SeqCst), 0);
    assert_eq!(yard.runner.runs.load(Ordering::SeqCst), 0);
    assert_eq!(tool_call_count(&yard.runtime, &instance), 0);
    expect_ok(block_on(yard.runtime.stop_app(&instance)), "stop app");
}

#[test]
fn in_flight_old_generation_callback_is_rejected_after_reload_publication() {
    let gate = ScriptedGate::new();
    let (entered_tx, entered_rx) = channel();
    let generator = expect_ok(
        ScriptedGenerator::with_text("scripted/model", "held"),
        "build gated generator",
    )
    .with_gate(gate.clone())
    .with_entry_signal(entered_tx);
    let yard =
        build_environment_with_provider("reload-in-flight", Provider::new(Arc::new(generator)));
    let instance = expect_ok(
        block_on(
            yard.runtime
                .start_app(fencing_app("1.0.0", FENCING_APP_V1), vec![tools_package()]),
        ),
        "start gated fencing app",
    );
    let handle = yard.runtime.handle();
    grant_all(&handle, &instance, FENCING_APP_ID);
    let old_runtime = handle
        .app_runtime(&instance)
        .unwrap_or_else(|| panic!("the app runtime must be active"));
    let old_generation = old_runtime.generation();
    let old_context = CallContext::new()
        .with_app(FENCING_APP_ID)
        .with_instance(instance.as_str())
        .with_plugin(FENCING_APP_ID)
        .with_activation_generation(old_generation.to_string())
        .with_cancellation(Cancellation::new());

    let (callback_tx, callback_rx) = channel();
    let callback_context = old_context.clone();
    let callback_thread = thread::spawn(move || {
        let result =
            block_on(old_runtime.invoke_command("gated_write", HostValue::Null, &callback_context));
        let _sent = callback_tx.send(result);
    });
    match entered_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => {}
        Err(error) => panic!("the old callback never reached the model call: {error}"),
    }

    let reload_handle = handle.clone();
    let reload_instance = instance.clone();
    let (reload_tx, reload_rx) = channel();
    let reload_thread = thread::spawn(move || {
        let result = block_on(
            reload_handle.reload_app(&reload_instance, fencing_app("2.0.0", FENCING_APP_V2)),
        );
        let _sent = reload_tx.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut committed = false;
    while Instant::now() < deadline {
        let generation = handle
            .app_runtime(&instance)
            .map(|runtime| runtime.generation());
        if generation.is_some_and(|generation| generation != old_generation) {
            committed = true;
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        committed,
        "the reload must publish the new generation while the old callback is gated"
    );

    // Approve storage for the freshly published generation before the old
    // callback resumes: the old callback must not be able to borrow it.
    let _subject = expect_ok(
        handle.declare_plugin_capabilities(
            &instance,
            FENCING_APP_ID,
            CapabilityDeclaration::new([CapabilityRequest::Storage(StorageScope::App)]),
        ),
        "declare storage for new generation",
    );
    let _grants = expect_ok(
        handle.approve_plugin_capabilities(
            &instance,
            FENCING_APP_ID,
            [CapabilityGrant::Storage(StorageScope::App)],
        ),
        "approve storage for new generation",
    );
    let prompt = expect_ok(
        InteractionPrompt::new(
            InteractionKind::Approval,
            "stale interaction",
            HostValue::Null,
        ),
        "interaction prompt",
    );
    let stale_interaction = expect_err(
        handle.request_interaction(&old_context, prompt),
        "old-generation interaction request",
    );
    assert_eq!(
        stale_interaction.code(),
        RuntimeErrorCode::InteractionRejected
    );

    gate.open();
    let callback_result = match callback_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(result) => result,
        Err(error) => panic!("the old callback did not finish after the gate opened: {error}"),
    };
    if callback_thread.join().is_err() {
        panic!("the old callback thread panicked");
    }
    let reload_result = match reload_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(result) => result,
        Err(error) => panic!("the reload did not finish after the gate opened: {error}"),
    };
    if reload_thread.join().is_err() {
        panic!("the reload thread panicked");
    }
    let outcome = expect_ok(reload_result, "gated reload");
    assert_eq!(outcome.version().as_str(), "2.0.0");
    match callback_result {
        Ok(value) => {
            assert_eq!(
                value.get("generate_ok"),
                Some(&HostValue::Bool(true)),
                "the gated model call must complete after the gate opens: {value:?}"
            );
            assert_eq!(
                value.get("write_ok"),
                Some(&HostValue::Bool(false)),
                "a stale callback must not perform a storage write: {value:?}"
            );
            let write_error = value
                .get("write_error")
                .and_then(HostValue::as_str)
                .unwrap_or_default();
            assert!(
                write_error.contains("CAPABILITY_DENIED"),
                "the stale storage call must fail generation fencing: {write_error}"
            );
            assert_eq!(
                value.get("job_ok"),
                Some(&HostValue::Bool(false)),
                "a stale callback must not submit a job: {value:?}"
            );
            let job_error = value
                .get("job_error")
                .and_then(HostValue::as_str)
                .unwrap_or_default();
            assert!(
                job_error.contains("CAPABILITY_DENIED") || job_error.contains("JOB_REJECTED"),
                "the stale job submission must fail generation fencing: {job_error}"
            );
        }
        Err(error) => panic!("the stale callback must return its structured denial, not {error}"),
    }
    assert_eq!(
        yard.storage.counts().2,
        0,
        "the stale callback must not write storage before or after reload publication"
    );
    let read_old = expect_ok(
        block_on(yard.runtime.run(&instance, "read_old", HostValue::Null)),
        "new generation storage read",
    );
    assert_eq!(
        read_old.value().get("value"),
        Some(&HostValue::String("none".to_owned())),
        "the new generation's approved storage must stay unmodified by the stale callback"
    );
    expect_ok(block_on(yard.runtime.stop_app(&instance)), "stop app");
}
