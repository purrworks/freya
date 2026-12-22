//! Configurable network capability adapter over a replaceable transport seam.
//!
//! [`NetworkAdapter`] owns host-issued authority records, the exact host
//! allowlist bound into each [`NetworkAccess`], request/response limits and
//! optional deadline timer. It holds no HTTP/TLS dependency: the replaceable
//! [`NetworkTransport`] seam is either absent (every authorized request fails
//! closed with [`NetworkErrorCode::TransportUnavailable`]) or supplied by host
//! composition.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use freya_kernel::Cancellation;

use super::access::{validate_identity, NetworkAccess};
use super::backend::NetworkBackend;
use super::error::{NetworkError, NetworkErrorCode};
use super::host::NetworkHost;
use super::limits::NetworkLimits;
use super::request::{NetworkRequest, NetworkResponse};
use super::transport::{NetworkTimer, NetworkTransport, NetworkTransportCall};

static NEXT_BACKEND_ID: AtomicU64 = AtomicU64::new(1);

/// Network capability adapter with host-issued authority and a replaceable
/// transport.
///
/// The adapter carries no Lua, provider, frontend, kernel or runtime type. Host
/// composition creates it with validated [`NetworkLimits`], optionally installs
/// a [`NetworkTransport`] and [`NetworkTimer`], issues access only through
/// [`NetworkBackend::issue_access`] after host capability authorization and
/// calls [`NetworkBackend::stop_instance`] when an app instance stops. With no
/// configured transport the adapter fails closed and never falls back to
/// unconfined networking.
pub struct NetworkAdapter {
    limits: NetworkLimits,
    transport: Option<Arc<dyn NetworkTransport>>,
    timer: Option<Arc<dyn NetworkTimer>>,
    backend_id: u64,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    next_access: u64,
    accesses: BTreeMap<u64, AccessState>,
    stopped_instances: BTreeSet<(String, String)>,
}

impl Inner {
    fn new() -> Self {
        Self {
            next_access: 0,
            accesses: BTreeMap::new(),
            stopped_instances: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AccessRecord {
    app_id: String,
    instance_id: String,
    allowed_hosts: Vec<NetworkHost>,
}

#[derive(Clone, Debug)]
enum AccessState {
    Active(AccessRecord),
    Revoked(AccessRecord),
}

impl NetworkAdapter {
    /// Creates a network adapter with validated limits and no configured
    /// transport.
    ///
    /// Every authorized request fails closed with
    /// [`NetworkErrorCode::TransportUnavailable`] until host composition
    /// installs a real transport through [`NetworkAdapter::with_transport`].
    ///
    /// # Errors
    ///
    /// Returns [`NetworkErrorCode::InvalidConfig`] when the limits are
    /// unusable.
    pub fn new(limits: NetworkLimits) -> Result<Self, NetworkError> {
        limits.validate()?;
        Ok(Self {
            limits,
            transport: None,
            timer: None,
            backend_id: NEXT_BACKEND_ID.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(Inner::new()),
        })
    }

    /// Creates a network adapter with validated limits and a configured
    /// transport backend.
    ///
    /// # Errors
    ///
    /// Returns [`NetworkErrorCode::InvalidConfig`] when the limits are
    /// unusable.
    pub fn with_transport(
        limits: NetworkLimits,
        transport: Arc<dyn NetworkTransport>,
    ) -> Result<Self, NetworkError> {
        let mut adapter = Self::new(limits)?;
        adapter.transport = Some(transport);
        Ok(adapter)
    }

    /// Installs a host-supplied deadline timer.
    ///
    /// A configured transport that does not enforce deadlines itself requires
    /// this timer; without it calls fail closed with
    /// [`NetworkErrorCode::TimeoutUnenforced`].
    pub fn with_timer(mut self, timer: Arc<dyn NetworkTimer>) -> Self {
        self.timer = Some(timer);
        self
    }

    /// Returns the configured network limits.
    pub const fn limits(&self) -> &NetworkLimits {
        &self.limits
    }

    /// Returns whether a transport backend is configured.
    pub fn has_transport(&self) -> bool {
        self.transport.is_some()
    }

    fn authorize(
        &self,
        inner: &Inner,
        access: &NetworkAccess,
    ) -> Result<AccessRecord, NetworkError> {
        if access.backend_id() != self.backend_id {
            return Err(access_denied(
                "the network access was not issued by this network adapter",
            ));
        }
        let state = inner.accesses.get(&access.access_id()).ok_or_else(|| {
            access_denied("the network access is unknown or was not issued by this adapter")
        })?;
        let record = match state {
            AccessState::Active(record) => record,
            AccessState::Revoked(_) => {
                return Err(revoked(
                    "the network access has been revoked or its instance stopped",
                ));
            }
        };
        if record.app_id != access.app_id()
            || record.instance_id != access.instance_id()
            || record.allowed_hosts.as_slice() != access.allowed_hosts()
        {
            return Err(access_denied(
                "the network access does not match the authority issued by this adapter",
            ));
        }
        Ok(record.clone())
    }
}

#[async_trait]
impl NetworkBackend for NetworkAdapter {
    fn issue_access(
        &self,
        app_id: &str,
        instance_id: &str,
        approved_hosts: &[NetworkHost],
    ) -> Result<NetworkAccess, NetworkError> {
        validate_identity(app_id, instance_id)?;
        if approved_hosts.is_empty() {
            return Err(NetworkError::new(
                NetworkErrorCode::InvalidRequest,
                "a network access requires at least one exact approved host",
            ));
        }
        let allowed_hosts: Vec<NetworkHost> = approved_hosts
            .iter()
            .cloned()
            .collect::<BTreeSet<NetworkHost>>()
            .into_iter()
            .collect();
        let mut inner = lock(&self.inner);
        if inner
            .stopped_instances
            .contains(&(app_id.to_owned(), instance_id.to_owned()))
        {
            return Err(revoked(
                "the app instance has stopped and cannot receive a new network access",
            ));
        }
        let record = AccessRecord {
            app_id: app_id.to_owned(),
            instance_id: instance_id.to_owned(),
            allowed_hosts: allowed_hosts.clone(),
        };
        let access_id = inner
            .next_access
            .checked_add(1)
            .ok_or_else(|| unavailable("the network access identity space is exhausted"))?;
        inner.next_access = access_id;
        let _previous = inner
            .accesses
            .insert(access_id, AccessState::Active(record));
        Ok(NetworkAccess::new(
            self.backend_id,
            access_id,
            app_id.to_owned(),
            instance_id.to_owned(),
            allowed_hosts,
        ))
    }

    fn revoke_access(&self, access: &NetworkAccess) -> bool {
        if access.backend_id() != self.backend_id {
            return false;
        }
        let mut inner = lock(&self.inner);
        let Some(state) = inner.accesses.get_mut(&access.access_id()) else {
            return false;
        };
        let record = match state {
            AccessState::Active(record)
                if record.app_id == access.app_id()
                    && record.instance_id == access.instance_id()
                    && record.allowed_hosts.as_slice() == access.allowed_hosts() =>
            {
                record.clone()
            }
            AccessState::Active(_) | AccessState::Revoked(_) => return false,
        };
        *state = AccessState::Revoked(record);
        true
    }

    fn stop_instance(&self, app_id: &str, instance_id: &str) -> Result<usize, NetworkError> {
        validate_identity(app_id, instance_id)?;
        let mut inner = lock(&self.inner);
        let _inserted = inner
            .stopped_instances
            .insert((app_id.to_owned(), instance_id.to_owned()));
        let mut revoked_count = 0usize;
        for state in inner.accesses.values_mut() {
            let matches = match state {
                AccessState::Active(record) => {
                    record.app_id == app_id && record.instance_id == instance_id
                }
                AccessState::Revoked(_) => false,
            };
            if matches {
                let record = match state {
                    AccessState::Active(record) => record.clone(),
                    AccessState::Revoked(record) => record.clone(),
                };
                *state = AccessState::Revoked(record);
                revoked_count += 1;
            }
        }
        Ok(revoked_count)
    }

    async fn send(
        &self,
        access: &NetworkAccess,
        request: NetworkRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<NetworkResponse, NetworkError> {
        let record = {
            let inner = lock(&self.inner);
            self.authorize(&inner, access)?
        };
        if !record.allowed_hosts.binary_search(request.host()).is_ok() {
            return Err(NetworkError::new(
                NetworkErrorCode::HostDenied,
                format!(
                    "network host `{}` is not in the access authority's approved host allowlist",
                    request.host()
                ),
            ));
        }
        let limits = &self.limits;
        let timeout = request.timeout().unwrap_or(limits.default_timeout());
        if timeout.is_zero() {
            return Err(NetworkError::new(
                NetworkErrorCode::InvalidRequest,
                "a network request timeout of zero refuses every call",
            ));
        }
        if timeout > limits.max_timeout() {
            return Err(NetworkError::new(
                NetworkErrorCode::InvalidRequest,
                format!(
                    "network request timeout {:?} exceeds the configured maximum {:?}",
                    timeout,
                    limits.max_timeout()
                ),
            ));
        }
        if request.payload().len() > limits.max_request_bytes() {
            return Err(NetworkError::new(
                NetworkErrorCode::RequestTooLarge,
                format!(
                    "network request payload exceeds the {} byte limit",
                    limits.max_request_bytes()
                ),
            ));
        }
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(cancelled("the network request was cancelled"));
        }

        let transport = self.transport.as_deref().ok_or_else(|| {
            NetworkError::new(
                NetworkErrorCode::TransportUnavailable,
                "no network transport backend is configured; the request fails closed instead of using unconfined networking",
            )
        })?;
        let enforces_timeouts = transport.enforces_timeouts();
        let timer = self.timer.as_deref();
        if !enforces_timeouts && timer.is_none() {
            return Err(NetworkError::new(
                NetworkErrorCode::TimeoutUnenforced,
                "the network transport does not enforce deadlines and no network timer is configured",
            ));
        }
        let call =
            NetworkTransportCall::new(timeout, limits.max_response_bytes(), cancellation.cloned());
        let future = transport.send(request, call);
        let response = if enforces_timeouts && cancellation.is_none() {
            future.await?
        } else {
            let guarded_timeout = if enforces_timeouts {
                None
            } else {
                Some(timeout)
            };
            guard_transport(future, guarded_timeout, timer, cancellation).await?
        };

        {
            let inner = lock(&self.inner);
            let _record = self.authorize(&inner, access)?;
        }
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(cancelled("the network request was cancelled"));
        }
        if response.payload().len() > limits.max_response_bytes() {
            return Err(NetworkError::new(
                NetworkErrorCode::ResponseTooLarge,
                format!(
                    "network response payload exceeds the {} byte limit",
                    limits.max_response_bytes()
                ),
            ));
        }
        Ok(response)
    }
}

impl fmt::Debug for NetworkAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NetworkAdapter")
            .field("limits", &self.limits)
            .field("has_transport", &self.transport.is_some())
            .field("has_timer", &self.timer.is_some())
            .finish_non_exhaustive()
    }
}

async fn guard_transport<F>(
    future: F,
    timeout: Option<Duration>,
    timer: Option<&dyn NetworkTimer>,
    cancellation: Option<&Cancellation>,
) -> Result<NetworkResponse, NetworkError>
where
    F: Future<Output = Result<NetworkResponse, NetworkError>> + Send,
{
    if let Some(cancellation) = cancellation {
        if cancellation.is_cancelled() {
            return Err(cancelled("the network request was cancelled"));
        }
    }
    if timeout.is_some() && timer.is_none() {
        return Err(NetworkError::new(
            NetworkErrorCode::TimeoutUnenforced,
            "a network deadline cannot be enforced without a network timer",
        ));
    }
    if timeout.is_none() && cancellation.is_none() {
        return future.await;
    }

    let mut future = Box::pin(future);
    let mut cancellation_wait = cancellation.map(|token| Box::pin(token.cancelled()));
    let mut timer_wait = match (timeout, timer) {
        (Some(duration), Some(timer)) => Some(timer.sleep(duration)),
        _ => None,
    };

    std::future::poll_fn(|context| {
        use std::task::Poll;
        if let Poll::Ready(output) = future.as_mut().poll(context) {
            return Poll::Ready(output);
        }
        if let Some(wait) = cancellation_wait.as_mut() {
            if wait.as_mut().poll(context).is_ready() {
                return Poll::Ready(Err(cancelled("the network request was cancelled")));
            }
        }
        if let Some(wait) = timer_wait.as_mut() {
            if wait.as_mut().poll(context).is_ready() {
                return Poll::Ready(Err(NetworkError::new(
                    NetworkErrorCode::Timeout,
                    "the network request exceeded its deadline",
                )));
            }
        }
        Poll::Pending
    })
    .await
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn access_denied(message: impl Into<String>) -> NetworkError {
    NetworkError::new(NetworkErrorCode::AccessDenied, message)
}

fn revoked(message: impl Into<String>) -> NetworkError {
    NetworkError::new(NetworkErrorCode::Revoked, message)
}

fn cancelled(message: impl Into<String>) -> NetworkError {
    NetworkError::new(NetworkErrorCode::Cancelled, message)
}

fn unavailable(message: impl Into<String>) -> NetworkError {
    NetworkError::new(NetworkErrorCode::Unavailable, message)
}
