//! Contract tests for the host-issued network capability adapter.
//!
//! These tests drive the public `freya-capabilities` network API from outside
//! the crate with deterministic fake transports and timers. No real network is
//! touched. They assert exact host validation and allowlist matching,
//! undeclared/denied/revoked/foreign authority denial before transport,
//! request and response bounds, enforced and unenforced deadlines,
//! cancellation, fail-closed transport-unavailable behaviour, structured
//! transport errors and concurrent authority/revocation safety.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use async_trait::async_trait;
use freya_capabilities::{
    NetworkAccess, NetworkAdapter, NetworkBackend, NetworkError, NetworkErrorCode, NetworkHost,
    NetworkLimits, NetworkRequest, NetworkResponse, NetworkTimer, NetworkTransport,
    NetworkTransportCall,
};
use freya_kernel::Cancellation;

fn expect_ok<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn expect_err<T, E: fmt::Display>(result: Result<T, E>, context: &str) -> E {
    match result {
        Ok(_) => panic!("{context}: expected an error"),
        Err(error) => error,
    }
}

fn expect_code<T>(
    result: Result<T, NetworkError>,
    code: NetworkErrorCode,
    context: &str,
) -> NetworkError {
    let error = expect_err(result, context);
    assert_eq!(error.code(), code, "{context}: unexpected error code");
    assert!(
        !error.message().is_empty(),
        "{context}: empty error message"
    );
    error
}

fn join<T>(handle: JoinHandle<T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(_) => panic!("network worker thread panicked"),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    loop {
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut context = Context::from_waker(&waker);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

struct ThreadWaker(thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

struct ImmediateTimer {
    durations: Mutex<Vec<Duration>>,
}

impl ImmediateTimer {
    fn new() -> Self {
        Self {
            durations: Mutex::new(Vec::new()),
        }
    }

    fn durations(&self) -> Vec<Duration> {
        lock(&self.durations).clone()
    }
}

impl NetworkTimer for ImmediateTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        lock(&self.durations).push(duration);
        Box::pin(std::future::ready(()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedCall {
    host: String,
    payload: Vec<u8>,
    timeout: Duration,
    max_response_bytes: usize,
    cancellation_present: bool,
}

struct RecordingTransport {
    calls: AtomicUsize,
    records: Mutex<Vec<RecordedCall>>,
    response: Vec<u8>,
    enforces_timeouts: bool,
}

impl RecordingTransport {
    fn new(response: impl Into<Vec<u8>>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            records: Mutex::new(Vec::new()),
            response: response.into(),
            enforces_timeouts: false,
        }
    }

    fn with_enforces_timeouts(mut self, enforces_timeouts: bool) -> Self {
        self.enforces_timeouts = enforces_timeouts;
        self
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn records(&self) -> Vec<RecordedCall> {
        lock(&self.records).clone()
    }
}

#[async_trait]
impl NetworkTransport for RecordingTransport {
    fn enforces_timeouts(&self) -> bool {
        self.enforces_timeouts
    }

    async fn send(
        &self,
        request: NetworkRequest,
        call: NetworkTransportCall,
    ) -> Result<NetworkResponse, NetworkError> {
        let _ = self.calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.records).push(RecordedCall {
            host: request.host().as_str().to_owned(),
            payload: request.payload().to_vec(),
            timeout: call.timeout(),
            max_response_bytes: call.max_response_bytes(),
            cancellation_present: call.cancellation().is_some(),
        });
        Ok(NetworkResponse::new(self.response.clone()))
    }
}

struct PendingTransport {
    calls: AtomicUsize,
    entered: Mutex<Option<mpsc::Sender<()>>>,
    enforces_timeouts: bool,
}

impl PendingTransport {
    fn new(entered: mpsc::Sender<()>, enforces_timeouts: bool) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            entered: Mutex::new(Some(entered)),
            enforces_timeouts,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl NetworkTransport for PendingTransport {
    fn enforces_timeouts(&self) -> bool {
        self.enforces_timeouts
    }

    async fn send(
        &self,
        _request: NetworkRequest,
        _call: NetworkTransportCall,
    ) -> Result<NetworkResponse, NetworkError> {
        let _ = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(sender) = lock(&self.entered).take() {
            let _ = sender.send(());
        }
        std::future::pending::<()>().await;
        Ok(NetworkResponse::new(Vec::new()))
    }
}

struct FailingTransport {
    error: NetworkError,
}

#[async_trait]
impl NetworkTransport for FailingTransport {
    async fn send(
        &self,
        _request: NetworkRequest,
        _call: NetworkTransportCall,
    ) -> Result<NetworkResponse, NetworkError> {
        Err(self.error.clone())
    }
}

fn host(value: &str) -> NetworkHost {
    expect_ok(NetworkHost::new(value), "valid network host")
}

fn request(host_value: &str, payload: &[u8]) -> NetworkRequest {
    NetworkRequest::new(host(host_value), payload.to_vec())
}

fn issue(
    adapter: &NetworkAdapter,
    app_id: &str,
    instance_id: &str,
    hosts: &[&str],
) -> NetworkAccess {
    let hosts: Vec<NetworkHost> = hosts.iter().map(|value| host(value)).collect();
    expect_ok(
        adapter.issue_access(app_id, instance_id, &hosts),
        "issue network access",
    )
}

fn adapter_with(
    transport: Arc<dyn NetworkTransport>,
    timer: Arc<ImmediateTimer>,
) -> NetworkAdapter {
    expect_ok(
        NetworkAdapter::with_transport(NetworkLimits::default(), transport),
        "network adapter",
    )
    .with_timer(timer)
}

#[test]
fn exact_host_validation_rejects_schemes_ports_paths_wildcards_and_traversal() {
    for valid in [
        "api.example.com",
        "example.com",
        "localhost",
        "xn--bcher-kva.example",
        "a1.b-2.example",
    ] {
        let parsed = host(valid);
        assert_eq!(parsed.as_str(), valid);
        assert_eq!(parsed.to_string(), valid);
    }

    let overlong_label = format!("{}.example.com", "a".repeat(64));
    let overlong_host = format!("{}.{}.{}", "a".repeat(63), "b".repeat(63), "c".repeat(130));
    let invalid = [
        String::new(),
        "API.example.com".to_owned(),
        "api.Example.com".to_owned(),
        "https://api.example.com".to_owned(),
        "http://api.example.com".to_owned(),
        "api.example.com:443".to_owned(),
        "api.example.com/path".to_owned(),
        "api.example.com.".to_owned(),
        ".example.com".to_owned(),
        "example..com".to_owned(),
        "*.example.com".to_owned(),
        "api_example.com".to_owned(),
        "api.example.com?x=1".to_owned(),
        "api.example.com#fragment".to_owned(),
        "-bad.example.com".to_owned(),
        "bad-.example.com".to_owned(),
        "../example.com".to_owned(),
        "api.example.com\\path".to_owned(),
        "api example.com".to_owned(),
        overlong_label,
        overlong_host,
    ];
    for value in invalid {
        let error = expect_err(NetworkHost::new(value.clone()), "invalid network host");
        assert_eq!(
            error.code(),
            NetworkErrorCode::InvalidHost,
            "host {value:?} must be rejected"
        );
        assert!(!error.message().is_empty());
    }
}

#[test]
fn exact_host_allowlist_denies_subdomains_siblings_and_unlisted_hosts_before_transport() {
    let transport = Arc::new(RecordingTransport::new(b"answer".to_vec()));
    let timer = Arc::new(ImmediateTimer::new());
    let adapter = adapter_with(
        Arc::clone(&transport) as Arc<dyn NetworkTransport>,
        Arc::clone(&timer),
    );
    let access = issue(
        &adapter,
        "purrworks.research",
        "freya.instance.1",
        &["other.example.com", "api.example.com", "api.example.com"],
    );
    assert_eq!(access.app_id(), "purrworks.research");
    assert_eq!(access.instance_id(), "freya.instance.1");
    assert_eq!(
        access
            .allowed_hosts()
            .iter()
            .map(NetworkHost::as_str)
            .collect::<Vec<_>>(),
        vec!["api.example.com", "other.example.com"]
    );
    assert!(access.allows_host(&host("api.example.com")));
    assert!(!access.allows_host(&host("sub.api.example.com")));

    let response = expect_ok(
        block_on(adapter.send(&access, request("api.example.com", b"payload"), None)),
        "allowlisted request",
    );
    assert_eq!(response.payload(), b"answer");
    assert_eq!(transport.calls(), 1);
    let records = transport.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].host, "api.example.com");
    assert_eq!(records[0].payload, b"payload");
    assert_eq!(records[0].timeout, NetworkLimits::DEFAULT_TIMEOUT);
    assert_eq!(
        records[0].max_response_bytes,
        NetworkLimits::DEFAULT_MAX_RESPONSE_BYTES
    );
    assert!(!records[0].cancellation_present);
    assert_eq!(timer.durations(), vec![NetworkLimits::DEFAULT_TIMEOUT]);

    for denied in [
        "www.api.example.com",
        "sub.api.example.com",
        "example.com",
        "api.example.com.evil",
        "other.example.com.evil",
        "unlisted.example.com",
    ] {
        expect_code(
            block_on(adapter.send(&access, request(denied, b"x"), None)),
            NetworkErrorCode::HostDenied,
            "host outside exact allowlist",
        );
    }
    assert_eq!(
        transport.calls(),
        1,
        "denied hosts must be rejected before the transport runs"
    );
}

#[test]
fn issuance_rejects_invalid_identities_and_empty_allowlists() {
    let adapter = expect_ok(
        NetworkAdapter::new(NetworkLimits::default()),
        "unconfigured network adapter",
    );
    for (app_id, instance_id) in [
        ("", "freya.instance.1"),
        ("purrworks.research", ""),
        ("Bad.App", "freya.instance.1"),
        ("purrworks.research", "freya..instance"),
        ("app/id", "freya.instance.1"),
        ("purrworks.research", "freya.instance/1"),
    ] {
        expect_code(
            adapter.issue_access(app_id, instance_id, &[host("api.example.com")]),
            NetworkErrorCode::InvalidIdentity,
            "invalid network access identity",
        );
    }
    expect_code(
        adapter.issue_access("purrworks.research", "freya.instance.1", &[]),
        NetworkErrorCode::InvalidRequest,
        "empty network allowlist",
    );
    assert!(!adapter.has_transport());
    assert!(!format!("{adapter:?}").is_empty());
}

#[test]
fn foreign_unknown_revoked_and_stopped_authority_are_denied_before_transport() {
    let transport_a = Arc::new(RecordingTransport::new(b"a".to_vec()));
    let transport_b = Arc::new(RecordingTransport::new(b"b".to_vec()));
    let timer_a = Arc::new(ImmediateTimer::new());
    let timer_b = Arc::new(ImmediateTimer::new());
    let adapter_a = adapter_with(
        Arc::clone(&transport_a) as Arc<dyn NetworkTransport>,
        timer_a,
    );
    let adapter_b = adapter_with(
        Arc::clone(&transport_b) as Arc<dyn NetworkTransport>,
        timer_b,
    );
    let access_a = issue(
        &adapter_a,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let access_b = issue(
        &adapter_b,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );

    expect_code(
        block_on(adapter_b.send(&access_a, request("api.example.com", b"x"), None)),
        NetworkErrorCode::AccessDenied,
        "foreign adapter access",
    );
    assert_eq!(transport_b.calls(), 0);
    assert!(!adapter_a.revoke_access(&access_b));
    assert!(!adapter_b.revoke_access(&access_a));

    assert!(adapter_a.revoke_access(&access_a));
    assert!(!adapter_a.revoke_access(&access_a));
    expect_code(
        block_on(adapter_a.send(&access_a, request("api.example.com", b"x"), None)),
        NetworkErrorCode::Revoked,
        "revoked access",
    );
    assert_eq!(transport_a.calls(), 0);

    let second = issue(
        &adapter_a,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let sibling = issue(
        &adapter_a,
        "purrworks.research",
        "freya.instance.2",
        &["api.example.com"],
    );
    assert_eq!(
        expect_ok(
            adapter_a.stop_instance("purrworks.research", "freya.instance.1"),
            "stop instance",
        ),
        1
    );
    assert_eq!(
        expect_ok(
            adapter_a.stop_instance("purrworks.research", "freya.instance.1"),
            "repeat stop",
        ),
        0
    );
    expect_code(
        block_on(adapter_a.send(&second, request("api.example.com", b"x"), None)),
        NetworkErrorCode::Revoked,
        "stopped instance access",
    );
    expect_code(
        adapter_a.issue_access(
            "purrworks.research",
            "freya.instance.1",
            &[host("api.example.com")],
        ),
        NetworkErrorCode::Revoked,
        "stopped identity cannot regain network authority",
    );
    let response = expect_ok(
        block_on(adapter_a.send(&sibling, request("api.example.com", b"x"), None)),
        "other instance keeps its network authority",
    );
    assert_eq!(response.payload(), b"a");
    assert_eq!(transport_a.calls(), 1);
}

#[test]
fn request_limits_response_bounds_and_timeouts_are_enforced_fail_closed() {
    let limits = expect_ok(
        NetworkLimits::new(4, 4, Duration::from_millis(50), Duration::from_millis(100)),
        "bounded network limits",
    );
    let transport = Arc::new(RecordingTransport::new(vec![b'x'; 5]));
    let timer = Arc::new(ImmediateTimer::new());
    let adapter = expect_ok(
        NetworkAdapter::with_transport(limits, Arc::clone(&transport) as Arc<dyn NetworkTransport>),
        "bounded network adapter",
    )
    .with_timer(Arc::clone(&timer) as Arc<dyn NetworkTimer>);
    let access = issue(
        &adapter,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );

    expect_code(
        block_on(adapter.send(&access, request("api.example.com", b"12345"), None)),
        NetworkErrorCode::RequestTooLarge,
        "request payload bound",
    );
    assert_eq!(transport.calls(), 0);

    expect_code(
        NetworkRequest::new(host("api.example.com"), Vec::new()).with_timeout(Duration::ZERO),
        NetworkErrorCode::InvalidRequest,
        "zero request timeout",
    );
    let excessive_timeout = expect_ok(
        NetworkRequest::new(host("api.example.com"), Vec::new())
            .with_timeout(Duration::from_millis(101)),
        "excessive timeout request",
    );
    expect_code(
        block_on(adapter.send(&access, excessive_timeout, None)),
        NetworkErrorCode::InvalidRequest,
        "timeout above configured maximum",
    );
    assert_eq!(transport.calls(), 0);

    expect_code(
        block_on(adapter.send(&access, request("api.example.com", b"1234"), None)),
        NetworkErrorCode::ResponseTooLarge,
        "response payload bound",
    );
    assert_eq!(transport.calls(), 1);

    let explicit = expect_ok(
        request("api.example.com", b"ok").with_timeout(Duration::from_millis(75)),
        "explicit timeout",
    );
    let transport_ok = Arc::new(RecordingTransport::new(b"ok".to_vec()));
    let timer_ok = Arc::new(ImmediateTimer::new());
    let adapter_ok = expect_ok(
        NetworkAdapter::with_transport(
            limits,
            Arc::clone(&transport_ok) as Arc<dyn NetworkTransport>,
        ),
        "bounded network adapter ok",
    )
    .with_timer(Arc::clone(&timer_ok) as Arc<dyn NetworkTimer>);
    let access_ok = issue(
        &adapter_ok,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let response = expect_ok(
        block_on(adapter_ok.send(&access_ok, explicit, None)),
        "explicit timeout request",
    );
    assert_eq!(response.payload(), b"ok");
    let records = transport_ok.records();
    assert_eq!(records[0].timeout, Duration::from_millis(75));
    assert_eq!(records[0].max_response_bytes, 4);
    assert_eq!(timer_ok.durations(), vec![Duration::from_millis(75)]);
}

#[test]
fn deadlines_fail_closed_when_unenforced_and_time_out_through_a_timer() {
    let immediate = Arc::new(RecordingTransport::new(b"ok".to_vec()));
    let unenforced = expect_ok(
        NetworkAdapter::with_transport(
            NetworkLimits::default(),
            Arc::clone(&immediate) as Arc<dyn NetworkTransport>,
        ),
        "network adapter without timer",
    );
    let access = issue(
        &unenforced,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    expect_code(
        block_on(unenforced.send(&access, request("api.example.com", b"x"), None)),
        NetworkErrorCode::TimeoutUnenforced,
        "non-enforcing transport without timer",
    );
    assert_eq!(
        immediate.calls(),
        0,
        "an unenforceable deadline must fail before the transport runs"
    );

    let (entered_tx, entered_rx) = mpsc::channel();
    let pending = Arc::new(PendingTransport::new(entered_tx, false));
    let timer = Arc::new(ImmediateTimer::new());
    let timed = expect_ok(
        NetworkAdapter::with_transport(
            NetworkLimits::default(),
            Arc::clone(&pending) as Arc<dyn NetworkTransport>,
        ),
        "timed network adapter",
    )
    .with_timer(Arc::clone(&timer) as Arc<dyn NetworkTimer>);
    let timed_access = issue(
        &timed,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let timeout_request = expect_ok(
        request("api.example.com", b"x").with_timeout(Duration::from_millis(125)),
        "timed request",
    );
    let error = expect_code(
        block_on(timed.send(&timed_access, timeout_request, None)),
        NetworkErrorCode::Timeout,
        "pending transport deadline",
    );
    assert!(error.message().contains("deadline"), "{error}");
    assert_eq!(pending.calls(), 1);
    assert_eq!(timer.durations(), vec![Duration::from_millis(125)]);
    assert!(entered_rx.try_recv().is_ok());

    let enforcing =
        Arc::new(RecordingTransport::new(b"enforced".to_vec()).with_enforces_timeouts(true));
    let enforced = expect_ok(
        NetworkAdapter::with_transport(
            NetworkLimits::default(),
            Arc::clone(&enforcing) as Arc<dyn NetworkTransport>,
        ),
        "enforcing transport adapter",
    );
    let enforced_access = issue(
        &enforced,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let response = expect_ok(
        block_on(enforced.send(&enforced_access, request("api.example.com", b"x"), None)),
        "transport-enforced deadline needs no timer",
    );
    assert_eq!(response.payload(), b"enforced");
    assert_eq!(
        enforcing.records()[0].timeout,
        NetworkLimits::DEFAULT_TIMEOUT
    );
}

#[test]
fn cancellation_is_observed_before_and_during_transport() {
    let transport = Arc::new(RecordingTransport::new(b"ok".to_vec()));
    let timer = Arc::new(ImmediateTimer::new());
    let adapter = adapter_with(Arc::clone(&transport) as Arc<dyn NetworkTransport>, timer);
    let access = issue(
        &adapter,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let cancellation = Cancellation::new();
    cancellation.cancel();
    expect_code(
        block_on(adapter.send(
            &access,
            request("api.example.com", b"x"),
            Some(&cancellation),
        )),
        NetworkErrorCode::Cancelled,
        "pre-cancelled network request",
    );
    assert_eq!(transport.calls(), 0);

    let (entered_tx, entered_rx) = mpsc::channel();
    let pending = Arc::new(PendingTransport::new(entered_tx, true));
    let in_flight = expect_ok(
        NetworkAdapter::with_transport(
            NetworkLimits::default(),
            Arc::clone(&pending) as Arc<dyn NetworkTransport>,
        ),
        "in-flight network adapter",
    );
    let in_flight_access = issue(
        &in_flight,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let token = Cancellation::new();
    let worker = {
        let token = token.clone();
        thread::spawn(move || {
            block_on(in_flight.send(
                &in_flight_access,
                request("api.example.com", b"x"),
                Some(&token),
            ))
        })
    };
    match entered_rx.recv() {
        Ok(()) => {}
        Err(_) => panic!("pending transport was not entered"),
    }
    token.cancel();
    let result = join(worker);
    expect_code(
        result,
        NetworkErrorCode::Cancelled,
        "in-flight cancellation",
    );
    assert_eq!(pending.calls(), 1);
}

#[test]
fn unconfigured_adapter_fails_closed_without_unconfined_fallback() {
    let adapter = expect_ok(
        NetworkAdapter::new(NetworkLimits::default()),
        "unconfigured network adapter",
    );
    assert!(!adapter.has_transport());
    let access = issue(
        &adapter,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    expect_code(
        block_on(adapter.send(&access, request("api.example.com", b"x"), None)),
        NetworkErrorCode::TransportUnavailable,
        "no configured transport",
    );
    expect_code(
        block_on(adapter.send(&access, request("other.example.com", b"x"), None)),
        NetworkErrorCode::HostDenied,
        "host denial precedes transport availability",
    );
    assert!(adapter.revoke_access(&access));
    expect_code(
        block_on(adapter.send(&access, request("api.example.com", b"x"), None)),
        NetworkErrorCode::Revoked,
        "revocation precedes transport availability",
    );
}

#[test]
fn transport_context_carries_cancellation_and_structured_errors_survive() {
    let transport = Arc::new(RecordingTransport::new(b"ok".to_vec()));
    let timer = Arc::new(ImmediateTimer::new());
    let adapter = adapter_with(Arc::clone(&transport) as Arc<dyn NetworkTransport>, timer);
    let access = issue(
        &adapter,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let token = Cancellation::new();
    expect_ok(
        block_on(adapter.send(&access, request("api.example.com", b"hello"), Some(&token))),
        "request with cancellation context",
    );
    let records = transport.records();
    assert!(records[0].cancellation_present);
    assert_eq!(records[0].payload, b"hello");

    let upstream = NetworkError::new(NetworkErrorCode::TransportFailed, "dns lookup failed");
    let failing_timer = Arc::new(ImmediateTimer::new());
    let failing = expect_ok(
        NetworkAdapter::with_transport(
            NetworkLimits::default(),
            Arc::new(FailingTransport {
                error: upstream.clone(),
            }) as Arc<dyn NetworkTransport>,
        ),
        "failing transport adapter",
    )
    .with_timer(failing_timer);
    let failing_access = issue(
        &failing,
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let returned = expect_err(
        block_on(failing.send(&failing_access, request("api.example.com", b"x"), None)),
        "transport failure",
    );
    assert_eq!(returned, upstream);
    assert_eq!(returned.code(), NetworkErrorCode::TransportFailed);
    assert_eq!(returned.message(), "dns lookup failed");
}

#[test]
fn error_codes_have_stable_network_spellings() {
    let cases = [
        (NetworkErrorCode::InvalidConfig, "NETWORK_INVALID_CONFIG"),
        (
            NetworkErrorCode::InvalidIdentity,
            "NETWORK_INVALID_IDENTITY",
        ),
        (NetworkErrorCode::InvalidHost, "NETWORK_INVALID_HOST"),
        (NetworkErrorCode::InvalidRequest, "NETWORK_INVALID_REQUEST"),
        (NetworkErrorCode::AccessDenied, "NETWORK_ACCESS_DENIED"),
        (NetworkErrorCode::Revoked, "NETWORK_REVOKED"),
        (NetworkErrorCode::HostDenied, "NETWORK_HOST_DENIED"),
        (
            NetworkErrorCode::RequestTooLarge,
            "NETWORK_REQUEST_TOO_LARGE",
        ),
        (
            NetworkErrorCode::ResponseTooLarge,
            "NETWORK_RESPONSE_TOO_LARGE",
        ),
        (NetworkErrorCode::Timeout, "NETWORK_TIMEOUT"),
        (NetworkErrorCode::Cancelled, "NETWORK_CANCELLED"),
        (
            NetworkErrorCode::TimeoutUnenforced,
            "NETWORK_TIMEOUT_UNENFORCED",
        ),
        (
            NetworkErrorCode::TransportUnavailable,
            "NETWORK_TRANSPORT_UNAVAILABLE",
        ),
        (
            NetworkErrorCode::TransportFailed,
            "NETWORK_TRANSPORT_FAILED",
        ),
        (NetworkErrorCode::Unavailable, "NETWORK_UNAVAILABLE"),
    ];
    for (code, spelling) in cases {
        assert_eq!(code.as_str(), spelling);
        assert_eq!(code.to_string(), spelling);
        let error = NetworkError::new(code, "detail");
        assert_eq!(error.code(), code);
        assert_eq!(error.message(), "detail");
        assert_eq!(error.to_string(), format!("[{spelling}] detail"));
    }
}

#[test]
fn invalid_limits_are_rejected() {
    for result in [
        NetworkLimits::new(0, 4, Duration::from_millis(1), Duration::from_millis(2)),
        NetworkLimits::new(4, 0, Duration::from_millis(1), Duration::from_millis(2)),
        NetworkLimits::new(4, 4, Duration::ZERO, Duration::from_millis(2)),
        NetworkLimits::new(4, 4, Duration::from_millis(1), Duration::ZERO),
        NetworkLimits::new(4, 4, Duration::from_millis(3), Duration::from_millis(2)),
    ] {
        expect_code(
            result,
            NetworkErrorCode::InvalidConfig,
            "invalid network limits",
        );
    }
}

#[test]
fn concurrent_sends_and_revocation_are_safe() {
    let transport = Arc::new(RecordingTransport::new(b"ok".to_vec()));
    let timer = Arc::new(ImmediateTimer::new());
    let adapter = Arc::new(adapter_with(
        Arc::clone(&transport) as Arc<dyn NetworkTransport>,
        timer,
    ));
    let access = issue(
        adapter.as_ref(),
        "purrworks.research",
        "freya.instance.1",
        &["api.example.com"],
    );
    let workers = 8;
    let barrier = Arc::new(Barrier::new(workers + 1));
    let mut handles = Vec::new();
    for _ in 0..workers {
        let adapter = Arc::clone(&adapter);
        let access = access.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let _arrived = barrier.wait();
            block_on(adapter.send(&access, request("api.example.com", b"x"), None))
        }));
    }
    let revoker = {
        let adapter = Arc::clone(&adapter);
        let access = access.clone();
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let _arrived = barrier.wait();
            adapter.revoke_access(&access)
        })
    };
    for handle in handles {
        match join(handle) {
            Ok(response) => assert_eq!(response.payload(), b"ok"),
            Err(error) => assert_eq!(error.code(), NetworkErrorCode::Revoked),
        }
    }
    assert!(join(revoker));
    expect_code(
        block_on(adapter.send(&access, request("api.example.com", b"x"), None)),
        NetworkErrorCode::Revoked,
        "send after concurrent revocation",
    );
}
