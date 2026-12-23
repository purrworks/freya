//! Contract tests for runtime network broker wiring and the `freya.network`
//! SDK over the network adapter, transport and timer seams.
//!
//! These tests drive public runtime APIs with a spy network backend wrapping
//! the real `NetworkAdapter` over a replaceable fake transport and timer. They
//! assert the rules the wiring exists to preserve: every request requires an
//! exact host-declared and host-approved `Network(host)` grant checked before
//! any backend access; access is issued per exact host and reused; requests,
//! payloads, timeouts, binary responses and limits cross correctly; adapter
//! failures map to structured `NETWORK_*` codes without leaking transport
//! details or payload bytes; unload, reload, instance stop, host revocation and
//! runtime drop revoke accesses and call backend stop hooks; instances and apps
//! stay isolated; and cancellation or stop during an in-flight request returns
//! promptly without hanging.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use freya_capabilities::{
    NetworkAdapter, NetworkBackend, NetworkError, NetworkErrorCode, NetworkHost as BackendHost,
    NetworkLimits, NetworkRequest, NetworkResponse, NetworkTimer, NetworkTransport,
    NetworkTransportCall,
};
use freya_kernel::Cancellation as KernelCancellation;
use freya_runtime::{
    AppInstanceId, CapabilityDeclaration, CapabilityGrant, CapabilityRequest, HostValue,
    LuaPackage, NetworkHost, PackageManifest, PackageSource, Runtime, RuntimeErrorCode,
    RuntimeHandle,
};

use common::{block_on, expect_ok};

static NEXT_TEMP_ROOT: AtomicU64 = AtomicU64::new(1);

const APP_ID: &str = "network.app.one";
const OTHER_APP_ID: &str = "network.app.two";
const PLUGIN_ID: &str = "network.plugin.service";

const APP_SOURCE: &str = r#"
local function wrap(fn)
    local ok, result = pcall(fn)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end

freya.app.command("request", function(input)
    return wrap(function()
        local options = { host = input.host, payload = input.payload }
        if input.timeout_ms ~= nil then
            options.timeout_ms = input.timeout_ms
        end
        return freya.network.request(options)
    end)
end)

freya.app.command("binary_request", function()
    return wrap(function()
        local response = freya.network.request({
            host = "api.example.com",
            payload = string.char(0, 255, 128),
        })
        return response == "ok"
    end)
end)

freya.app.command("probe", function()
    return {
        ok = true,
        value = {
            token_nil = freya.network.token == nil,
            transport_nil = freya.network.transport == nil,
            allowed_hosts_nil = freya.network.allowed_hosts == nil,
            other_nil = freya.network.other == nil,
        },
    }
end)
"#;

const SERVICE_APP_SOURCE: &str = r#"
freya.app.command("plugin_op", function(input)
    return freya.services.call("network.plugin.service", input)
end)
"#;

const PLUGIN_SOURCE: &str = r#"
freya.context.register_service("network.plugin.service", function(input)
    local ok, result = pcall(function()
        return freya.network.request({
            host = input.host,
            payload = input.payload,
        })
    end)
    if ok then
        return { ok = true, value = result }
    end
    return { ok = false, error = tostring(result) }
end)
"#;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let counter = NEXT_TEMP_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-runtime-network-{label}-{}-{counter}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap_or_else(|error| {
            panic!("cannot create temp root `{}`: {error}", path.display())
        });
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct TransportRequest {
    host: String,
    payload: Vec<u8>,
    timeout: Option<Duration>,
}

struct FakeTransport {
    requests: Mutex<Vec<TransportRequest>>,
    result: Mutex<Result<Vec<u8>, NetworkError>>,
    enforces_timeouts: bool,
    block_until_cancelled: AtomicBool,
    entered: Mutex<Option<SyncSender<()>>>,
    cancelled: AtomicBool,
}

impl FakeTransport {
    fn responding(response: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            result: Mutex::new(Ok(response.to_vec())),
            enforces_timeouts: true,
            block_until_cancelled: AtomicBool::new(false),
            entered: Mutex::new(None),
            cancelled: AtomicBool::new(false),
        })
    }

    fn without_timeout_enforcement(response: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            result: Mutex::new(Ok(response.to_vec())),
            enforces_timeouts: false,
            block_until_cancelled: AtomicBool::new(false),
            entered: Mutex::new(None),
            cancelled: AtomicBool::new(false),
        })
    }

    fn requests(&self) -> Vec<TransportRequest> {
        lock(&self.requests).clone()
    }

    fn set_result(&self, result: Result<Vec<u8>, NetworkError>) {
        *lock(&self.result) = result;
    }
}

#[async_trait::async_trait]
impl NetworkTransport for FakeTransport {
    fn enforces_timeouts(&self) -> bool {
        self.enforces_timeouts
    }

    async fn send(
        &self,
        request: NetworkRequest,
        call: NetworkTransportCall,
    ) -> Result<NetworkResponse, NetworkError> {
        lock(&self.requests).push(TransportRequest {
            host: request.host().as_str().to_owned(),
            payload: request.payload().to_vec(),
            timeout: request.timeout(),
        });
        if self.block_until_cancelled.load(Ordering::Acquire) {
            if let Some(entered) = lock(&self.entered).as_ref() {
                let _ = entered.try_send(());
            }
            match call.cancellation() {
                Some(cancellation) => {
                    if !cancellation.is_cancelled() {
                        cancellation.cancelled().await;
                    }
                }
                None => std::future::pending::<()>().await,
            }
            self.cancelled.store(true, Ordering::Release);
            return Err(NetworkError::new(
                NetworkErrorCode::Cancelled,
                "the transport observed cancellation",
            ));
        }
        let outcome = match &*lock(&self.result) {
            Ok(bytes) => Ok(NetworkResponse::new(bytes.clone())),
            Err(error) => Err(error.clone()),
        };
        outcome
    }
}

struct ImmediateTimer;

impl NetworkTimer for ImmediateTimer {
    fn sleep(
        &self,
        _duration: Duration,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
        Box::pin(std::future::ready(()))
    }
}

struct SpyNetworkBackend {
    inner: NetworkAdapter,
    issue_calls: AtomicUsize,
    revoke_calls: AtomicUsize,
    stop_calls: AtomicUsize,
    send_override: Mutex<Option<NetworkError>>,
    issued_subjects: Mutex<Vec<(String, String)>>,
    issued_hosts: Mutex<Vec<Vec<String>>>,
    stop_instances: Mutex<Vec<(String, String)>>,
    fail_stop: AtomicBool,
}

impl SpyNetworkBackend {
    fn new(inner: NetworkAdapter) -> Arc<Self> {
        Arc::new(Self {
            inner,
            issue_calls: AtomicUsize::new(0),
            revoke_calls: AtomicUsize::new(0),
            stop_calls: AtomicUsize::new(0),
            send_override: Mutex::new(None),
            issued_subjects: Mutex::new(Vec::new()),
            issued_hosts: Mutex::new(Vec::new()),
            stop_instances: Mutex::new(Vec::new()),
            fail_stop: AtomicBool::new(false),
        })
    }

    fn count(&self, counter: &AtomicUsize) -> usize {
        counter.load(Ordering::SeqCst)
    }

    fn transport_requests(&self, transport: &FakeTransport) -> Vec<TransportRequest> {
        transport.requests()
    }
}

#[async_trait::async_trait]
impl NetworkBackend for SpyNetworkBackend {
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_hosts: &[BackendHost],
    ) -> Result<freya_capabilities::NetworkAccess, NetworkError> {
        let _ = self.issue_calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.issued_subjects).push((app_id.to_owned(), instance_id.to_owned()));
        lock(&self.issued_hosts).push(
            approved_hosts
                .iter()
                .map(|host| host.as_str().to_owned())
                .collect(),
        );
        self.inner.issue_access(app_id, instance_id, approved_hosts)
    }

    fn revoke_access(&self, access: &freya_capabilities::NetworkAccess) -> bool {
        let _ = self.revoke_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.revoke_access(access)
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, NetworkError> {
        let _ = self.stop_calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.stop_instances).push((app_id.to_owned(), instance_id.to_owned()));
        if self.fail_stop.load(Ordering::SeqCst) {
            return Err(NetworkError::new(
                NetworkErrorCode::Unavailable,
                "cannot stop instance at /secret/network/endpoint",
            ));
        }
        self.inner.stop_instance(app_id, instance_id)
    }

    async fn send(
        &self,
        access: &freya_capabilities::NetworkAccess,
        request: NetworkRequest,
        cancellation: Option<&KernelCancellation>,
    ) -> Result<NetworkResponse, NetworkError> {
        let override_error = lock(&self.send_override).clone();
        if let Some(error) = override_error {
            return Err(error);
        }
        self.inner.send(access, request, cancellation).await
    }
}

fn spy_runtime(
    transport: Option<&Arc<FakeTransport>>,
    limits: NetworkLimits,
    timer: Option<Arc<dyn NetworkTimer>>,
) -> (Runtime, Arc<SpyNetworkBackend>) {
    let adapter = match transport {
        Some(transport) => match NetworkAdapter::with_transport(limits, transport.clone()) {
            Ok(adapter) => match timer {
                Some(timer) => adapter.with_timer(timer),
                None => adapter,
            },
            Err(error) => panic!("building the network adapter failed: {error}"),
        },
        None => match NetworkAdapter::new(limits) {
            Ok(adapter) => match timer {
                Some(timer) => adapter.with_timer(timer),
                None => adapter,
            },
            Err(error) => panic!("building the network adapter failed: {error}"),
        },
    };
    let spy = SpyNetworkBackend::new(adapter);
    let runtime = Runtime::without_provider_with_network_backend(spy.clone());
    (runtime, spy)
}

fn lua_call(
    runtime: &RuntimeHandle,
    instance: &AppInstanceId,
    command: &str,
    input: HostValue,
) -> LuaOutcome {
    let outcome = expect_ok(block_on(runtime.run(instance, command, input)));
    let map = outcome.value();
    let ok = matches!(map.get("ok"), Some(HostValue::Bool(true)));
    let error = map
        .get("error")
        .and_then(HostValue::as_str)
        .unwrap_or("")
        .to_owned();
    LuaOutcome {
        ok,
        value: map.get("value").cloned(),
        error,
    }
}

struct LuaOutcome {
    ok: bool,
    value: Option<HostValue>,
    error: String,
}

fn request_input(host: &str, payload: &str, timeout_ms: Option<i64>) -> HostValue {
    let mut map = BTreeMap::new();
    let _previous = map.insert("host".to_owned(), HostValue::String(host.to_owned()));
    let _previous = map.insert("payload".to_owned(), HostValue::String(payload.to_owned()));
    if let Some(timeout_ms) = timeout_ms {
        let _previous = map.insert("timeout_ms".to_owned(), HostValue::Integer(timeout_ms));
    }
    HostValue::Map(map)
}

fn runtime_host(value: &str) -> NetworkHost {
    match NetworkHost::new(value) {
        Ok(host) => host,
        Err(error) => panic!("invalid test host `{value}`: {error}"),
    }
}

fn declare_network(
    runtime: &RuntimeHandle,
    instance: &AppInstanceId,
    plugin: &str,
    hosts: &[&str],
) {
    let requests: Vec<CapabilityRequest> = hosts
        .iter()
        .map(|host| CapabilityRequest::Network(runtime_host(host)))
        .collect();
    let _subject = expect_ok(runtime.declare_plugin_capabilities(
        instance,
        plugin,
        CapabilityDeclaration::new(requests),
    ));
}

fn approve_network(
    runtime: &RuntimeHandle,
    instance: &AppInstanceId,
    plugin: &str,
    hosts: &[&str],
) {
    let grants: Vec<CapabilityGrant> = hosts
        .iter()
        .map(|host| CapabilityGrant::Network(runtime_host(host)))
        .collect();
    let _effective = expect_ok(runtime.approve_plugin_capabilities(instance, plugin, grants));
}

fn grant_network(runtime: &RuntimeHandle, instance: &AppInstanceId, plugin: &str, hosts: &[&str]) {
    declare_network(runtime, instance, plugin, hosts);
    approve_network(runtime, instance, plugin, hosts);
}

fn app_package(id: &str) -> LuaPackage {
    LuaPackage::new(id, "1.0.0")
        .with_source(PackageSource::inline(APP_SOURCE, format!("@{id}/init.lua")))
}

fn start(runtime: &Runtime, app_id: &str) -> AppInstanceId {
    expect_ok(block_on(runtime.start_app(app_package(app_id), Vec::new())))
}

#[test]
fn a_runtime_without_a_network_backend_fails_closed_with_network_unavailable() {
    let runtime = Runtime::without_provider();
    let instance = start(&runtime, APP_ID);
    grant_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);
    let outcome = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(!outcome.ok, "a request without a backend must fail closed");
    assert!(
        outcome.error.contains("NETWORK_UNAVAILABLE"),
        "unexpected error: {}",
        outcome.error
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn missing_or_mismatched_network_grants_are_rejected_before_backend_access() {
    let transport = FakeTransport::responding(b"ok");
    let (runtime, spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let instance = start(&runtime, APP_ID);

    let undeclared = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(!undeclared.ok);
    assert!(
        undeclared.error.contains("CAPABILITY_UNDECLARED")
            && undeclared.error.contains("NETWORK_REJECTED"),
        "unexpected undeclared error: {}",
        undeclared.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 0);
    assert!(transport.requests().is_empty());

    declare_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);
    let declared_only = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(!declared_only.ok);
    assert!(
        declared_only.error.contains("CAPABILITY_DENIED"),
        "unexpected declared-only error: {}",
        declared_only.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 0);
    assert!(transport.requests().is_empty());

    approve_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);
    let api_ok = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(api_ok.ok, "approved host must work: {}", api_ok.error);
    assert_eq!(spy.count(&spy.issue_calls), 1);
    assert_eq!(transport.requests().len(), 1);

    for host in [
        "cdn.example.com",
        "evil.api.example.com",
        "other.example.com",
    ] {
        let denied = lua_call(
            &runtime.handle(),
            &instance,
            "request",
            request_input(host, "hello", None),
        );
        assert!(!denied.ok, "host `{host}` must be denied");
        assert!(
            denied.error.contains("CAPABILITY_UNDECLARED"),
            "unexpected host error for `{host}`: {}",
            denied.error
        );
    }
    assert_eq!(spy.count(&spy.issue_calls), 1);
    assert_eq!(
        transport.requests().len(),
        1,
        "denied hosts must never reach the transport"
    );

    declare_network(
        &runtime.handle(),
        &instance,
        APP_ID,
        &["api.example.com", "cdn.example.com"],
    );
    let declared_not_approved = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("cdn.example.com", "hello", None),
    );
    assert!(!declared_not_approved.ok);
    assert!(
        declared_not_approved.error.contains("CAPABILITY_DENIED"),
        "unexpected cdn error: {}",
        declared_not_approved.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 1);
    assert_eq!(transport.requests().len(), 1);

    approve_network(&runtime.handle(), &instance, APP_ID, &["cdn.example.com"]);
    let cdn_ok = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("cdn.example.com", "hello", None),
    );
    assert!(
        cdn_ok.ok,
        "approved second host must work: {}",
        cdn_ok.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 2);
    assert_eq!(transport.requests().len(), 2);
    assert_eq!(
        lock(&spy.issued_hosts).clone(),
        vec![
            vec!["api.example.com".to_owned()],
            vec!["cdn.example.com".to_owned()]
        ],
        "each issued access must be scoped to exactly the requested host"
    );

    let wrong_grant = runtime.approve_plugin_capabilities(
        &instance,
        APP_ID,
        [CapabilityGrant::Network(runtime_host("evil.example.com"))],
    );
    assert_eq!(
        match wrong_grant {
            Ok(_) => panic!("approving an undeclared host must be rejected"),
            Err(error) => error.code(),
        },
        RuntimeErrorCode::CapabilityUndeclared
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn network_request_forwards_exact_host_payload_timeout_and_reuses_host_scoped_access() {
    let transport = FakeTransport::responding(b"ok");
    let (runtime, spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let instance = start(&runtime, APP_ID);
    grant_network(
        &runtime.handle(),
        &instance,
        APP_ID,
        &["api.example.com", "cdn.example.com"],
    );

    let outcome = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", Some(1500)),
    );
    assert!(outcome.ok, "request failed: {}", outcome.error);
    assert_eq!(outcome.value, Some(HostValue::String("ok".to_owned())));

    let first_binary = lua_call(
        &runtime.handle(),
        &instance,
        "binary_request",
        HostValue::Null,
    );
    assert!(
        first_binary.ok,
        "binary request failed: {}",
        first_binary.error
    );
    assert_eq!(first_binary.value, Some(HostValue::Bool(true)));

    let second = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(second.ok, "second request failed: {}", second.error);
    assert_eq!(spy.count(&spy.issue_calls), 1);

    let cdn = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("cdn.example.com", "other", Some(250)),
    );
    assert!(cdn.ok, "cdn request failed: {}", cdn.error);
    assert_eq!(spy.count(&spy.issue_calls), 2);

    let requests = spy.transport_requests(&transport);
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[0],
        TransportRequest {
            host: "api.example.com".to_owned(),
            payload: b"hello".to_vec(),
            timeout: Some(Duration::from_millis(1500)),
        }
    );
    assert_eq!(
        requests[1],
        TransportRequest {
            host: "api.example.com".to_owned(),
            payload: vec![0, 255, 128],
            timeout: None,
        }
    );
    assert_eq!(
        requests[2],
        TransportRequest {
            host: "api.example.com".to_owned(),
            payload: b"hello".to_vec(),
            timeout: None,
        }
    );
    assert_eq!(
        requests[3],
        TransportRequest {
            host: "cdn.example.com".to_owned(),
            payload: b"other".to_vec(),
            timeout: Some(Duration::from_millis(250)),
        }
    );
    assert_eq!(
        lock(&spy.issued_hosts).clone(),
        vec![
            vec!["api.example.com".to_owned()],
            vec!["cdn.example.com".to_owned()]
        ]
    );

    let probe = lua_call(&runtime.handle(), &instance, "probe", HostValue::Null);
    assert!(probe.ok);
    let probe_value = probe.value.unwrap_or(HostValue::Null);
    for field in [
        "token_nil",
        "transport_nil",
        "allowed_hosts_nil",
        "other_nil",
    ] {
        assert_eq!(
            probe_value.get(field),
            Some(&HostValue::Bool(true)),
            "probe field {field}"
        );
    }
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn network_errors_map_to_structured_codes_without_leaking_details() {
    let transport = FakeTransport::responding(b"ok");
    let (runtime, spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let instance = start(&runtime, APP_ID);
    grant_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);

    *lock(&spy.send_override) = Some(NetworkError::new(
        NetworkErrorCode::HostDenied,
        "host denied /secret/transport payload SECRET-BYTES",
    ));
    let host_denied = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "SECRET-BYTES", None),
    );
    assert!(!host_denied.ok);
    assert!(
        host_denied.error.contains("NETWORK_HOST_DENIED")
            && host_denied.error.contains("NETWORK_REJECTED"),
        "unexpected host-denied error: {}",
        host_denied.error
    );
    assert!(!host_denied.error.contains("SECRET"));
    assert!(!host_denied.error.contains("/secret"));
    *lock(&spy.send_override) = None;

    transport.set_result(Err(NetworkError::new(
        NetworkErrorCode::TransportFailed,
        "transport failed at /secret/path with SECRET-BYTES",
    )));
    let failed = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "SECRET-BYTES", None),
    );
    assert!(!failed.ok);
    assert!(
        failed.error.contains("NETWORK_TRANSPORT_FAILED")
            && failed.error.contains("NETWORK_FAILED"),
        "unexpected transport failure: {}",
        failed.error
    );
    assert!(!failed.error.contains("SECRET"));
    assert!(!failed.error.contains("/secret"));

    transport.set_result(Err(NetworkError::new(
        NetworkErrorCode::Cancelled,
        "transport cancelled SECRET-BYTES",
    )));
    let cancelled = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "SECRET-BYTES", None),
    );
    assert!(!cancelled.ok);
    assert!(
        cancelled.error.contains("NETWORK_CANCELLED"),
        "unexpected cancelled error: {}",
        cancelled.error
    );
    assert!(!cancelled.error.contains("SECRET"));

    let response_transport = FakeTransport::responding(&[b'x'; 5]);
    let response_limits =
        match NetworkLimits::new(1024, 4, Duration::from_secs(1), Duration::from_secs(2)) {
            Ok(limits) => limits,
            Err(error) => panic!("building response limits failed: {error}"),
        };
    let (response_runtime, _response_spy) =
        spy_runtime(Some(&response_transport), response_limits, None);
    let response_instance = start(&response_runtime, APP_ID);
    grant_network(
        &response_runtime.handle(),
        &response_instance,
        APP_ID,
        &["api.example.com"],
    );
    let oversized = lua_call(
        &response_runtime.handle(),
        &response_instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(!oversized.ok);
    assert!(
        oversized.error.contains("NETWORK_RESPONSE_TOO_LARGE")
            && oversized.error.contains("NETWORK_REJECTED"),
        "unexpected response-bound error: {}",
        oversized.error
    );
    assert!(!oversized.error.contains("xxxxx"));
    expect_ok(block_on(response_runtime.stop_app(&response_instance)));

    // A payload beyond the adapter's configured request bound is rejected
    // before the transport runs.
    let request_transport = FakeTransport::responding(b"ok");
    let tight = match NetworkLimits::new(2, 8, Duration::from_secs(1), Duration::from_secs(2)) {
        Ok(limits) => limits,
        Err(error) => panic!("building tight limits failed: {error}"),
    };
    let (tight_runtime, _tight_spy) = spy_runtime(Some(&request_transport), tight, None);
    let tight_instance = start(&tight_runtime, APP_ID);
    grant_network(
        &tight_runtime.handle(),
        &tight_instance,
        APP_ID,
        &["api.example.com"],
    );
    let too_large = lua_call(
        &tight_runtime.handle(),
        &tight_instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(!too_large.ok);
    assert!(
        too_large.error.contains("NETWORK_REQUEST_TOO_LARGE")
            && too_large.error.contains("NETWORK_REJECTED"),
        "unexpected request-bound error: {}",
        too_large.error
    );
    assert!(
        request_transport.requests().is_empty(),
        "an oversized payload must not reach the transport"
    );
    expect_ok(block_on(tight_runtime.stop_app(&tight_instance)));
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn network_transport_unavailable_and_timeout_unenforced_fail_closed() {
    let (runtime, _spy) = spy_runtime(None, NetworkLimits::default(), None);
    let instance = start(&runtime, APP_ID);
    grant_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);
    let unavailable = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(!unavailable.ok);
    assert!(
        unavailable.error.contains("NETWORK_TRANSPORT_UNAVAILABLE")
            && unavailable.error.contains("NETWORK_UNAVAILABLE"),
        "unexpected transport-unavailable error: {}",
        unavailable.error
    );
    expect_ok(block_on(runtime.stop_app(&instance)));

    let transport = FakeTransport::without_timeout_enforcement(b"ok");
    let (runtime, _spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let instance = start(&runtime, APP_ID);
    grant_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);
    let unenforced = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", Some(100)),
    );
    assert!(!unenforced.ok);
    assert!(
        unenforced.error.contains("NETWORK_TIMEOUT_UNENFORCED")
            && unenforced.error.contains("NETWORK_UNAVAILABLE"),
        "unexpected timeout-unenforced error: {}",
        unenforced.error
    );
    expect_ok(block_on(runtime.stop_app(&instance)));

    let timer_transport = FakeTransport::without_timeout_enforcement(b"ok");
    timer_transport
        .block_until_cancelled
        .store(true, Ordering::Release);
    let (runtime, _spy) = spy_runtime(
        Some(&timer_transport),
        NetworkLimits::default(),
        Some(Arc::new(ImmediateTimer)),
    );
    let instance = start(&runtime, APP_ID);
    grant_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);
    let timed_out = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", Some(100)),
    );
    assert!(!timed_out.ok);
    assert!(
        timed_out.error.contains("NETWORK_TIMEOUT") && timed_out.error.contains("NETWORK_FAILED"),
        "unexpected timeout error: {}",
        timed_out.error
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}

#[test]
fn plugin_reload_unload_host_revocation_and_stop_revoke_network_access() {
    let transport = FakeTransport::responding(b"ok");
    let (runtime, spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let app_package = LuaPackage::new("network.plugin.app", "1.0.0")
        .require(PLUGIN_ID)
        .with_source(PackageSource::inline(
            SERVICE_APP_SOURCE,
            "@network.plugin.app/init.lua",
        ));
    let plugin_package = LuaPackage::new(PLUGIN_ID, "1.0.0")
        .provide(PLUGIN_ID)
        .with_source(PackageSource::inline(
            PLUGIN_SOURCE,
            "@network.plugin.service/init.lua",
        ));
    let instance = expect_ok(block_on(
        runtime.start_app(app_package, vec![plugin_package.clone()]),
    ));
    // The caller app is the capability principal. A grant on the provider
    // plugin alone must not authorize the delegated service callback.
    grant_network(
        &runtime.handle(),
        &instance,
        PLUGIN_ID,
        &["api.example.com"],
    );
    let input = request_input("api.example.com", "hello", None);
    let undeclared = lua_call(&runtime.handle(), &instance, "plugin_op", input.clone());
    assert!(!undeclared.ok);
    assert!(
        undeclared.error.contains("CAPABILITY_UNDECLARED"),
        "the provider grant must not authorize the caller: {}",
        undeclared.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 0);
    assert!(transport.requests().is_empty());

    grant_network(
        &runtime.handle(),
        &instance,
        "network.plugin.app",
        &["api.example.com"],
    );
    let working = lua_call(&runtime.handle(), &instance, "plugin_op", input.clone());
    assert!(working.ok, "plugin request failed: {}", working.error);
    assert_eq!(spy.count(&spy.issue_calls), 1);

    // Revoking the provider's own capability subject never revokes the callers
    // authority, and a provider reload keeps serving the caller's grant.
    let revoked = expect_ok(runtime.revoke_plugin_capabilities(&instance, PLUGIN_ID));
    assert!(revoked >= 1);
    let still_caller = lua_call(&runtime.handle(), &instance, "plugin_op", input.clone());
    assert!(
        still_caller.ok,
        "provider revocation must not revoke the caller: {}",
        still_caller.error
    );
    let reloaded = expect_ok(block_on(
        runtime.reload_plugin(&instance, plugin_package.clone()),
    ));
    assert!(reloaded.previous_generation() != reloaded.generation());
    let after_reload = lua_call(&runtime.handle(), &instance, "plugin_op", input.clone());
    assert!(
        after_reload.ok,
        "reloaded plugin request failed: {}",
        after_reload.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 1);

    let revoke_before = spy.count(&spy.revoke_calls);
    let transport_calls = transport.requests().len();
    let _revoked = expect_ok(runtime.revoke_instance_capabilities(&instance));
    assert!(spy.count(&spy.revoke_calls) > revoke_before);
    let denied = lua_call(&runtime.handle(), &instance, "plugin_op", input);
    assert!(!denied.ok);
    assert!(
        denied.error.contains("CAPABILITY_REVOKED"),
        "unexpected instance-revoked error: {}",
        denied.error
    );
    assert_eq!(transport.requests().len(), transport_calls);

    expect_ok(block_on(runtime.stop_app(&instance)));
    assert!(spy.count(&spy.stop_calls) >= 1);
    let stops = lock(&spy.stop_instances).clone();
    assert!(
        stops
            .iter()
            .any(|(app, instance)| app == "network.plugin.app" && instance == instance.as_str()),
        "stop must record the exact app and instance identities"
    );
}

#[test]
fn network_requests_are_isolated_per_instance_and_app_and_concurrent_calls_share_access() {
    let transport = FakeTransport::responding(b"ok");
    let (runtime, spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let first = start(&runtime, APP_ID);
    grant_network(&runtime.handle(), &first, APP_ID, &["api.example.com"]);
    let other = start(&runtime, OTHER_APP_ID);
    grant_network(
        &runtime.handle(),
        &other,
        OTHER_APP_ID,
        &["api.example.com"],
    );
    let second_instance = start(&runtime, APP_ID);
    grant_network(
        &runtime.handle(),
        &second_instance,
        APP_ID,
        &["api.example.com"],
    );

    assert!(
        lua_call(
            &runtime.handle(),
            &first,
            "request",
            request_input("api.example.com", "one", None)
        )
        .ok
    );
    assert!(
        lua_call(
            &runtime.handle(),
            &other,
            "request",
            request_input("api.example.com", "two", None)
        )
        .ok
    );
    assert!(
        lua_call(
            &runtime.handle(),
            &second_instance,
            "request",
            request_input("api.example.com", "three", None)
        )
        .ok
    );
    assert_eq!(spy.count(&spy.issue_calls), 3);
    let subjects = lock(&spy.issued_subjects).clone();
    assert_eq!(subjects.len(), 3);
    assert_ne!(subjects[0], subjects[1]);
    assert_ne!(subjects[0], subjects[2]);
    assert_ne!(subjects[1], subjects[2]);

    let mut workers = Vec::new();
    for worker in 0..3 {
        let handle = runtime.handle();
        let instance = first.clone();
        workers.push(thread::spawn(move || {
            for index in 0..4 {
                let outcome = lua_call(
                    &handle,
                    &instance,
                    "request",
                    request_input("api.example.com", &format!("worker-{worker}-{index}"), None),
                );
                assert!(outcome.ok, "concurrent request failed: {}", outcome.error);
            }
        }));
    }
    for worker in workers {
        if let Err(error) = worker.join() {
            panic!("concurrent network worker panicked: {error:?}");
        }
    }
    assert_eq!(
        spy.count(&spy.issue_calls),
        3,
        "concurrent calls of one activation must share one host access"
    );

    expect_ok(block_on(runtime.stop_app(&first)));
    let stops = lock(&spy.stop_instances).clone();
    assert!(
        stops
            .iter()
            .any(|(app, instance)| app == APP_ID && instance == first.as_str()),
        "stopping the first instance must stop that instance"
    );
    assert!(
        !stops
            .iter()
            .any(|(app, instance)| app == APP_ID && instance == second_instance.as_str()),
        "stopping one instance must not stop a sibling instance"
    );
    let still_working = lua_call(
        &runtime.handle(),
        &other,
        "request",
        request_input("api.example.com", "still", None),
    );
    assert!(
        still_working.ok,
        "a sibling app must keep working after another instance stops: {}",
        still_working.error
    );
    expect_ok(block_on(runtime.stop_app(&other)));
    expect_ok(block_on(runtime.stop_app(&second_instance)));
}

#[test]
fn network_runtime_drop_revokes_access_and_reports_stop_errors_fail_closed() {
    let transport = FakeTransport::responding(b"ok");
    let (runtime, spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let instance = start(&runtime, APP_ID);
    grant_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);
    assert!(
        lua_call(
            &runtime.handle(),
            &instance,
            "request",
            request_input("api.example.com", "hello", None)
        )
        .ok
    );
    assert_eq!(spy.count(&spy.revoke_calls), 0);
    drop(runtime);
    assert!(
        spy.count(&spy.revoke_calls) >= 1,
        "dropping the runtime must revoke issued network accesses"
    );
    assert!(spy.count(&spy.stop_calls) >= 1);

    let transport = FakeTransport::responding(b"ok");
    let (runtime, spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let instance = start(&runtime, APP_ID);
    grant_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);
    spy.fail_stop.store(true, Ordering::SeqCst);
    let stop_error = match block_on(runtime.stop_app(&instance)) {
        Ok(_) => panic!("a failed stop cleanup must be reported fail-closed"),
        Err(error) => error,
    };
    assert_eq!(stop_error.code(), RuntimeErrorCode::NetworkUnavailable);
    assert!(
        stop_error.message().contains("NETWORK_UNAVAILABLE"),
        "unexpected stop error: {}",
        stop_error.message()
    );
    assert!(
        !stop_error.message().contains("/secret/network/endpoint"),
        "stop diagnostics must not leak endpoint details: {}",
        stop_error.message()
    );

    let abort_transport = FakeTransport::responding(b"ok");
    let (abort_runtime, abort_spy) =
        spy_runtime(Some(&abort_transport), NetworkLimits::default(), None);
    let broken = LuaPackage::new("network.broken.app", "1.0.0").with_source(PackageSource::inline(
        "this is not valid lua !!!",
        "@network.broken.app/init.lua",
    ));
    let abort_error = match block_on(abort_runtime.start_app(broken, Vec::new())) {
        Ok(_) => panic!("a package that fails to load must not start"),
        Err(error) => error,
    };
    assert!(
        abort_spy.count(&abort_spy.stop_calls) >= 1,
        "an aborted start must stop the partially started instance on the network backend: {abort_error}"
    );
    assert!(
        lock(&abort_spy.stop_instances)
            .iter()
            .any(|(app, _instance)| app == "network.broken.app"),
        "an aborted start must pass the app identity to the backend stop hook"
    );
}

#[test]
fn cancelling_a_run_or_stopping_an_instance_during_an_inflight_network_request_returns_promptly() {
    let transport = FakeTransport::responding(b"ok");
    transport
        .block_until_cancelled
        .store(true, Ordering::Release);
    let (entered_tx, entered_rx) = sync_channel(4);
    *lock(&transport.entered) = Some(entered_tx);
    let (runtime, _spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let instance = start(&runtime, APP_ID);
    grant_network(&runtime.handle(), &instance, APP_ID, &["api.example.com"]);

    let run = expect_ok(runtime.handle().start_run(
        &instance,
        "request",
        request_input("api.example.com", "hello", None),
    ));
    if let Err(error) = entered_rx.recv_timeout(Duration::from_secs(5)) {
        panic!("the network request never reached the transport: {error}");
    }
    run.cancel();
    match block_on(run.wait()) {
        Ok(_) => panic!("a cancelled network run must not complete"),
        Err(error) => assert_eq!(error.code(), RuntimeErrorCode::RunCancelled),
    }
    assert!(
        transport.cancelled.load(Ordering::SeqCst),
        "the transport must observe cancellation"
    );

    transport.cancelled.store(false, Ordering::SeqCst);
    let run = expect_ok(runtime.handle().start_run(
        &instance,
        "request",
        request_input("api.example.com", "again", None),
    ));
    if let Err(error) = entered_rx.recv_timeout(Duration::from_secs(5)) {
        panic!("the second network request never reached the transport: {error}");
    }
    expect_ok(block_on(runtime.stop_app(&instance)));
    let outcome = block_on(run.wait());
    assert!(
        outcome.is_err(),
        "stopping the instance must fail the in-flight network run"
    );
    assert!(
        transport.cancelled.load(Ordering::SeqCst),
        "stopping an instance must cancel the in-flight transport request"
    );
}

#[test]
fn manifest_network_declarations_need_host_approval() {
    let root = TempRoot::new("manifest");
    let package_root = root.path().join("manifest-app");
    expect_ok(fs::create_dir_all(&package_root));
    let manifest_source = r#"schema = "manifest/v1"
id = "network.manifest.app"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "init.lua"

[capabilities]
network = ["api.example.com"]
"#;
    expect_ok(fs::write(package_root.join("app.toml"), manifest_source));
    expect_ok(fs::write(package_root.join("init.lua"), APP_SOURCE));
    let manifest = expect_ok(PackageManifest::parse_file(package_root.join("app.toml")));
    let package = expect_ok(LuaPackage::from_manifest(manifest, &package_root));

    let transport = FakeTransport::responding(b"ok");
    let (runtime, spy) = spy_runtime(Some(&transport), NetworkLimits::default(), None);
    let instance = expect_ok(block_on(runtime.start_app(package, Vec::new())));
    assert!(
        expect_ok(runtime.effective_plugin_capabilities(&instance, "network.manifest.app"))
            .is_empty(),
        "a manifest declaration must never grant authority"
    );
    let denied = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(!denied.ok);
    assert!(
        denied.error.contains("CAPABILITY_DENIED"),
        "manifest declaration without host approval must deny: {}",
        denied.error
    );
    assert_eq!(spy.count(&spy.issue_calls), 0);

    let wrong = runtime.approve_plugin_capabilities(
        &instance,
        "network.manifest.app",
        [CapabilityGrant::Network(runtime_host("cdn.example.com"))],
    );
    assert_eq!(
        match wrong {
            Ok(_) => panic!("approving an undeclared host must be rejected"),
            Err(error) => error.code(),
        },
        RuntimeErrorCode::CapabilityUndeclared
    );
    let _grants = expect_ok(runtime.approve_plugin_capabilities(
        &instance,
        "network.manifest.app",
        [CapabilityGrant::Network(runtime_host("api.example.com"))],
    ));
    let allowed = lua_call(
        &runtime.handle(),
        &instance,
        "request",
        request_input("api.example.com", "hello", None),
    );
    assert!(
        allowed.ok,
        "approved manifest host must work: {}",
        allowed.error
    );
    expect_ok(block_on(runtime.stop_app(&instance)));
}
