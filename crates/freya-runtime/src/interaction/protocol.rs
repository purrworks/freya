//! Versioned (`interaction/v1`) interaction request and approval DTOs.
//!
//! This module defines the owned, application-independent contract for a
//! generic interaction request: a protocol version marker, a runtime-issued
//! [`InteractionRequestId`], a closed [`InteractionKind`] and
//! [`ApprovalDecision`] vocabulary, the requester-supplied [`InteractionPrompt`]
//! content and its runtime-bound [`InteractionRequest`] DTO, the opaque
//! [`InteractionToken`] carried by a read-only [`PendingInteraction`] view, the
//! frontend [`InteractionResponse`] and the requester [`InteractionResolution`].
//!
//! Every value is plain owned Rust data. No credential, Lua state, Rust
//! capability object, Rune element, window or GPU handle crosses this
//! contract; the bounded [`HostValue`] payload meaning belongs to the
//! requesting Lua plugin, and the runtime never interprets whether an approval
//! grants permission or applies an agent policy. `interaction/v1` defines one
//! generic kind, [`InteractionKind::Approval`], and a closed decision
//! vocabulary of approve, deny and cancel. The Lua approval SDK and the Rune
//! trusted-shell modal approval dialog consume this primitive; any guarded
//! tool approval policy remains a later milestone.

use std::fmt;

use freya_kernel::{Generation, KernelName, PluginId, ScopeId};
use freya_lua_host::{HostValue, ValueLimits};

use crate::capability::CapabilitySubject;
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::{AppInstanceId, RunId};

/// Version of the interaction request protocol carried by requests, pending
/// views and resolutions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InteractionProtocolVersion {
    /// Version 1, spelled `interaction/v1` in diagnostics and documentation.
    V1,
}

impl InteractionProtocolVersion {
    /// The protocol version the runtime currently implements.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable protocol spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "interaction/v1",
        }
    }
}

impl fmt::Display for InteractionProtocolVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Opaque, non-zero correlation identity of one interaction request.
///
/// The runtime allocates an identity when it registers a pending request and
/// reports the same identity in the request, its pending view, its resolution
/// and revocation queries. Identity alone grants nothing: only the opaque
/// [`InteractionToken`] authorizes answering the request. Zero is reserved, so
/// [`InteractionRequestId::new`] rejects it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InteractionRequestId(u64);

impl InteractionRequestId {
    /// Creates an interaction request identity from a non-zero number.
    ///
    /// Returns `None` when `value` is zero.
    pub const fn new(value: u64) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the numeric identity.
    pub const fn value(self) -> u64 {
        self.0
    }

    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

impl fmt::Display for InteractionRequestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "interaction:{}", self.0)
    }
}

/// An opaque, runtime-issued authority to answer one pending interaction.
///
/// Tokens are created only by the runtime's pending interaction table. The
/// field is private and the type has no public constructor, so a frontend or
/// Lua package cannot forge one; every issued token is unique, non-zero and
/// never reused. A token is bound to the pending request's app instance,
/// optional run, plugin, activation generation and kernel scope. The runtime
/// rejects unknown, forged, foreign, stale, revoked and already-resolved
/// tokens before any requester waiter or Lua callback observes a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InteractionToken(u64);

impl InteractionToken {
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl InteractionToken {
    /// Creates an opaque token value for frontend-adapter unit tests.
    ///
    /// This constructor is compiled only for this crate's unit tests or when
    /// the off-by-default `test-support` Cargo feature is enabled by downstream
    /// adapter tests. It is not part of the production contract: normal builds
    /// do not expose it, and the runtime rejects every token that its own
    /// pending interaction table did not issue.
    #[doc(hidden)]
    pub const fn for_test(raw: u64) -> Self {
        Self(raw)
    }
}

/// The generic category of one interaction request.
///
/// The v1 vocabulary is closed and contains only [`InteractionKind::Approval`]:
/// the requester asks the user or host to approve, deny or cancel a described
/// action. Whether that action is a tool call, a file write or any other
/// operation, and how the decision is applied, belongs to the requesting Lua
/// plugin; the runtime assigns no agent or chat policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InteractionKind {
    /// Request an approve, deny or cancel decision for a described action.
    Approval,
}

impl InteractionKind {
    /// Returns the stable lowercase kind spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approval => "approval",
        }
    }
}

impl fmt::Display for InteractionKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The closed decision vocabulary for one approval interaction.
///
/// A decision is plain data returned to the requester. Denying or cancelling
/// is a normal decision, not an error; the requester decides how to continue.
/// A structured [`RuntimeErrorCode::InteractionCancelled`] instead reports that
/// the runtime revoked the request before any decision was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ApprovalDecision {
    /// Approve the described action.
    Approve,
    /// Deny the described action.
    Deny,
    /// Dismiss or cancel the request without approving or denying it.
    Cancel,
}

impl ApprovalDecision {
    /// Returns the stable lowercase decision spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Deny => "deny",
            Self::Cancel => "cancel",
        }
    }
}

impl fmt::Display for ApprovalDecision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Requester-supplied content for one new interaction request.
///
/// A prompt carries only bounded human-readable text and a bounded
/// [`HostValue`] payload whose meaning belongs to the requesting plugin. The
/// runtime binds it to the live app instance, optional run, plugin, activation
/// generation, kernel scope and capability subject resolved from the
/// requester's `CallContext`, allocates the [`InteractionRequestId`] and
/// [`InteractionToken`] and validates `payload` against the runtime value
/// limits. No credential, Rust capability object, Lua state or frontend handle
/// is accepted here.
#[derive(Clone, Debug, PartialEq)]
pub struct InteractionPrompt {
    kind: InteractionKind,
    title: String,
    body: Option<String>,
    payload: HostValue,
}

impl InteractionPrompt {
    /// Maximum UTF-8 byte length of an interaction title.
    pub const MAX_TITLE_BYTES: usize = 256;

    /// Maximum UTF-8 byte length of an interaction body.
    pub const MAX_BODY_BYTES: usize = 4096;

    /// Creates a prompt for one interaction kind with a required title.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `title` is empty or
    /// longer than [`InteractionPrompt::MAX_TITLE_BYTES`] UTF-8 bytes.
    pub fn new(
        kind: InteractionKind,
        title: impl Into<String>,
        payload: HostValue,
    ) -> Result<Self, RuntimeError> {
        let title = title.into();
        if title.is_empty() || title.len() > Self::MAX_TITLE_BYTES {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                format!(
                    "an interaction title must be 1 to {} UTF-8 bytes",
                    Self::MAX_TITLE_BYTES
                ),
            ));
        }
        Ok(Self {
            kind,
            title,
            body: None,
            payload,
        })
    }

    /// Adds an optional human-readable body to the prompt.
    ///
    /// An empty body is allowed and stored as an explicit empty string.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when `body` is longer
    /// than [`InteractionPrompt::MAX_BODY_BYTES`] UTF-8 bytes.
    pub fn with_body(mut self, body: impl Into<String>) -> Result<Self, RuntimeError> {
        let body = body.into();
        if body.len() > Self::MAX_BODY_BYTES {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                format!(
                    "an interaction body must be at most {} UTF-8 bytes",
                    Self::MAX_BODY_BYTES
                ),
            ));
        }
        self.body = Some(body);
        Ok(self)
    }

    /// Returns the interaction kind.
    pub const fn kind(&self) -> InteractionKind {
        self.kind
    }

    /// Returns the required title.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Returns the optional body, or `None` when the prompt has no body.
    pub fn body(&self) -> Option<&str> {
        self.body.as_deref()
    }

    /// Returns the bounded plugin-defined payload.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the prompt and returns its bounded payload.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }

    pub(crate) fn into_parts(self) -> (InteractionKind, String, Option<String>, HostValue) {
        (self.kind, self.title, self.body, self.payload)
    }
}

/// The runtime-bound, read-only description of one pending interaction request.
///
/// The runtime constructs this value when it registers a pending request and
/// clones it into read-only [`PendingInteraction`] views for frontends. It
/// binds the request to the caller's runtime-resolved [`CapabilitySubject`]
/// (app package, app instance, plugin, activation generation and kernel scope)
/// and an optional [`RunId`], plus the bounded title, optional body and
/// plugin-defined payload. It never carries a credential, capability object,
/// Lua state or frontend handle.
#[derive(Clone, Debug, PartialEq)]
pub struct InteractionRequest {
    protocol_version: InteractionProtocolVersion,
    request_id: InteractionRequestId,
    kind: InteractionKind,
    subject: CapabilitySubject,
    run_id: Option<RunId>,
    title: String,
    body: Option<String>,
    payload: HostValue,
}

impl InteractionRequest {
    pub(crate) fn new(
        request_id: InteractionRequestId,
        kind: InteractionKind,
        subject: CapabilitySubject,
        run_id: Option<RunId>,
        title: String,
        body: Option<String>,
        payload: HostValue,
    ) -> Self {
        Self {
            protocol_version: InteractionProtocolVersion::CURRENT,
            request_id,
            kind,
            subject,
            run_id,
            title,
            body,
            payload,
        }
    }

    /// Returns the protocol version carried by the request.
    pub const fn protocol_version(&self) -> InteractionProtocolVersion {
        self.protocol_version
    }

    /// Returns the runtime-issued correlation identity.
    pub const fn request_id(&self) -> InteractionRequestId {
        self.request_id
    }

    /// Returns the generic interaction kind.
    pub const fn kind(&self) -> InteractionKind {
        self.kind
    }

    /// Returns the runtime-resolved capability subject the request is bound to.
    pub fn subject(&self) -> &CapabilitySubject {
        &self.subject
    }

    /// Returns the app package identity that owns the instance.
    pub fn app_id(&self) -> &KernelName {
        self.subject.app_id()
    }

    /// Returns the app instance identity the request belongs to.
    pub fn instance_id(&self) -> &AppInstanceId {
        self.subject.instance_id()
    }

    /// Returns the run identity the request is bound to, when there is one.
    ///
    /// A run-bound request is revoked when that run is cancelled or reaches a
    /// terminal state; an instance-bound request has no run binding.
    pub fn run_id(&self) -> Option<&RunId> {
        self.run_id.as_ref()
    }

    /// Returns the plugin identity that requested the interaction.
    pub fn plugin_id(&self) -> &PluginId {
        self.subject.plugin_id()
    }

    /// Returns the activation generation that requested the interaction.
    pub const fn generation(&self) -> Generation {
        self.subject.generation()
    }

    /// Returns the kernel scope that hosted the requesting activation.
    pub const fn scope_id(&self) -> ScopeId {
        self.subject.scope_id()
    }

    /// Returns the bounded human-readable title.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Returns the optional human-readable body.
    pub fn body(&self) -> Option<&str> {
        self.body.as_deref()
    }

    /// Returns the bounded plugin-defined payload.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }
}

/// An owned, revisioned snapshot of one app instance's pending interaction
/// requests.
///
/// The snapshot carries the owning app instance identity, a monotonic revision
/// that advances on every request open, resolution, revocation and instance
/// close, and owned [`PendingInteraction`] views ordered by request identity.
/// Frontends poll no state: [`RuntimeHandle::pending_interaction_snapshot`](crate::RuntimeHandle::pending_interaction_snapshot)
/// returns the current value and
/// [`RuntimeHandle::wait_pending_interaction_snapshot`](crate::RuntimeHandle::wait_pending_interaction_snapshot)
/// parks without busy waiting until the revision differs or the instance stops.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingInteractionSnapshot {
    instance_id: AppInstanceId,
    revision: u64,
    interactions: Vec<PendingInteraction>,
}

impl PendingInteractionSnapshot {
    pub(crate) fn new(
        instance_id: AppInstanceId,
        revision: u64,
        interactions: Vec<PendingInteraction>,
    ) -> Self {
        Self {
            instance_id,
            revision,
            interactions,
        }
    }

    /// Returns the app instance that owns these pending interactions.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the monotonic pending-table revision.
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns the owned pending views in ascending request identity order.
    pub fn interactions(&self) -> &[PendingInteraction] {
        &self.interactions
    }

    /// Returns whether no pending interaction request exists.
    pub fn is_empty(&self) -> bool {
        self.interactions.is_empty()
    }

    /// Returns how many pending interaction requests exist.
    pub fn len(&self) -> usize {
        self.interactions.len()
    }

    /// Consumes the snapshot and returns its pending views.
    pub fn into_interactions(self) -> Vec<PendingInteraction> {
        self.interactions
    }
}

#[cfg(any(test, feature = "test-support"))]
impl PendingInteractionSnapshot {
    /// Builds a pending interaction snapshot for frontend-adapter unit tests.
    ///
    /// This constructor is compiled only for this crate's unit tests or when
    /// the off-by-default `test-support` Cargo feature is enabled by downstream
    /// adapter tests. It constructs presentation data only: the resulting
    /// tokens are never issued by a runtime coordinator and every runtime
    /// resolve or revoke call rejects them with `INTERACTION_REJECTED`.
    #[doc(hidden)]
    pub fn for_test(
        instance_id: AppInstanceId,
        revision: u64,
        interactions: Vec<PendingInteraction>,
    ) -> Self {
        Self::new(instance_id, revision, interactions)
    }
}

/// A read-only frontend view of one pending interaction request.
///
/// A view carries the request description and the opaque, revocable
/// [`InteractionToken`] a frontend must present to answer it. It owns its data
/// and exposes no runtime table, kernel scope, Lua state, capability object or
/// other authority handle. Pending views are listed per app instance by
/// [`RuntimeHandle::pending_interactions`](crate::RuntimeHandle::pending_interactions).
#[derive(Clone, Debug, PartialEq)]
pub struct PendingInteraction {
    token: InteractionToken,
    request: InteractionRequest,
}

impl PendingInteraction {
    pub(crate) fn new(token: InteractionToken, request: InteractionRequest) -> Self {
        Self { token, request }
    }

    /// Returns the protocol version carried by the request.
    pub const fn protocol_version(&self) -> InteractionProtocolVersion {
        self.request.protocol_version()
    }

    /// Returns the opaque token that authorizes answering this request.
    pub const fn token(&self) -> InteractionToken {
        self.token
    }

    /// Returns the full runtime-bound request description.
    pub fn request(&self) -> &InteractionRequest {
        &self.request
    }

    /// Returns the runtime-issued request identity.
    pub const fn request_id(&self) -> InteractionRequestId {
        self.request.request_id()
    }

    /// Returns the generic interaction kind.
    pub const fn kind(&self) -> InteractionKind {
        self.request.kind()
    }

    /// Returns the app instance identity the request belongs to.
    pub fn instance_id(&self) -> &AppInstanceId {
        self.request.instance_id()
    }

    /// Returns the run identity the request is bound to, when there is one.
    pub fn run_id(&self) -> Option<&RunId> {
        self.request.run_id()
    }

    /// Returns the plugin identity that requested the interaction.
    pub fn plugin_id(&self) -> &PluginId {
        self.request.plugin_id()
    }

    /// Returns the activation generation that requested the interaction.
    pub const fn generation(&self) -> Generation {
        self.request.generation()
    }

    /// Returns the kernel scope that hosted the requesting activation.
    pub const fn scope_id(&self) -> ScopeId {
        self.request.scope_id()
    }

    /// Returns the bounded human-readable title.
    pub fn title(&self) -> &str {
        self.request.title()
    }

    /// Returns the optional human-readable body.
    pub fn body(&self) -> Option<&str> {
        self.request.body()
    }

    /// Returns the bounded plugin-defined payload.
    pub fn payload(&self) -> &HostValue {
        self.request.payload()
    }
}

#[cfg(any(test, feature = "test-support"))]
impl PendingInteraction {
    /// Builds a pending interaction view for frontend-adapter unit tests.
    ///
    /// This constructor is compiled only for this crate's unit tests or when
    /// the off-by-default `test-support` Cargo feature is enabled by downstream
    /// adapter tests. It constructs presentation data only: the resulting
    /// token is never issued by a runtime coordinator and every runtime resolve
    /// or revoke call rejects it with `INTERACTION_REJECTED`.
    #[doc(hidden)]
    pub fn for_test(
        instance: &AppInstanceId,
        request_id: u64,
        token: u64,
        title: impl Into<String>,
        body: Option<String>,
    ) -> Self {
        let subject = CapabilitySubject::new(
            KernelName::from_string("test.app".to_owned()),
            instance.clone(),
            PluginId::from_string("test.app".to_owned()),
            Generation::allocate(),
            freya_kernel::Scope::new_root().id(),
        );
        let request = InteractionRequest::new(
            InteractionRequestId::from_raw(request_id.max(1)),
            InteractionKind::Approval,
            subject,
            None,
            title.into(),
            body,
            HostValue::Null,
        );
        Self::new(InteractionToken::from_raw(token.max(1)), request)
    }
}

/// Frontend input answering one pending interaction request.
///
/// The response carries the opaque [`InteractionToken`] taken from a pending
/// view, one closed [`ApprovalDecision`] and a bounded [`HostValue`] payload.
/// The runtime validates the token, the pending binding (instance, run, plugin
/// generation and kernel scope) and the payload limits before recording the
/// single resolution. A replay, unknown, forged, foreign, stale, revoked or
/// terminal token is rejected with [`RuntimeErrorCode::InteractionRejected`].
#[derive(Clone, Debug, PartialEq)]
pub struct InteractionResponse {
    token: InteractionToken,
    decision: ApprovalDecision,
    payload: HostValue,
}

impl InteractionResponse {
    /// Creates a response for one pending interaction token.
    pub fn new(token: InteractionToken, decision: ApprovalDecision, payload: HostValue) -> Self {
        Self {
            token,
            decision,
            payload,
        }
    }

    /// Returns the opaque token that authorizes this response.
    pub const fn token(&self) -> InteractionToken {
        self.token
    }

    /// Returns the selected approval decision.
    pub const fn decision(&self) -> ApprovalDecision {
        self.decision
    }

    /// Returns the bounded plugin-defined response payload.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the response and returns its payload.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }

    pub(crate) fn into_parts(self) -> (InteractionToken, ApprovalDecision, HostValue) {
        (self.token, self.decision, self.payload)
    }
}

/// The single decision recorded for one interaction request.
///
/// A resolution is delivered once to the requester's
/// [`InteractionHandle`](crate::InteractionHandle). Both the frontend resolve
/// call and the requester wait observe this owned plain data; it is not a
/// capability or policy decision beyond the closed [`ApprovalDecision`] the
/// user or host selected.
#[derive(Clone, Debug, PartialEq)]
pub struct InteractionResolution {
    protocol_version: InteractionProtocolVersion,
    request_id: InteractionRequestId,
    decision: ApprovalDecision,
    payload: HostValue,
}

impl InteractionResolution {
    pub(crate) fn new(
        request_id: InteractionRequestId,
        decision: ApprovalDecision,
        payload: HostValue,
    ) -> Self {
        Self {
            protocol_version: InteractionProtocolVersion::CURRENT,
            request_id,
            decision,
            payload,
        }
    }

    /// Returns the protocol version carried by the resolution.
    pub const fn protocol_version(&self) -> InteractionProtocolVersion {
        self.protocol_version
    }

    /// Returns the correlation identity of the resolved request.
    pub const fn request_id(&self) -> InteractionRequestId {
        self.request_id
    }

    /// Returns the selected approval decision.
    pub const fn decision(&self) -> ApprovalDecision {
        self.decision
    }

    /// Returns the bounded plugin-defined response payload.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the resolution and returns its payload.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }
}

#[cfg(any(test, feature = "test-support"))]
impl InteractionResolution {
    /// Builds a resolution value for frontend-adapter unit tests.
    ///
    /// This constructor is compiled only for this crate's unit tests or when
    /// the off-by-default `test-support` Cargo feature is enabled by downstream
    /// adapter tests. It constructs presentation data only and never authorizes
    /// a runtime interaction; real resolutions are produced solely by the
    /// per-instance pending interaction table.
    #[doc(hidden)]
    pub fn for_test(request_id: InteractionRequestId, decision: ApprovalDecision) -> Self {
        Self::new(request_id, decision, HostValue::Null)
    }
}

/// Validates one interaction payload against the runtime value limits.
///
/// The walk is iterative so a deeply nested payload cannot recurse on the
/// caller's stack. A non-finite float, oversized string or map key, too many
/// entries or too much nesting is rejected with
/// [`RuntimeErrorCode::InteractionRejected`] before a request is registered or
/// a response consumes it.
pub(crate) fn validate_interaction_payload(
    kind: &str,
    payload: &HostValue,
    limits: &ValueLimits,
) -> Result<(), RuntimeError> {
    let mut stack = vec![(payload, 0usize)];
    while let Some((value, depth)) = stack.pop() {
        match value {
            HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => {}
            HostValue::Float(number) => {
                if !number.is_finite() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InteractionRejected,
                        format!("a {kind} number must be finite"),
                    ));
                }
            }
            HostValue::String(text) => {
                if text.len() > limits.max_string_bytes {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InteractionRejected,
                        format!("a {kind} string exceeded {} bytes", limits.max_string_bytes),
                    ));
                }
            }
            HostValue::Array(values) => {
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InteractionRejected,
                        format!("a {kind} nesting exceeded {} levels", limits.max_depth),
                    ));
                }
                if values.len() > limits.max_items {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InteractionRejected,
                        format!("a {kind} array exceeded {} entries", limits.max_items),
                    ));
                }
                for child in values {
                    stack.push((child, child_depth));
                }
            }
            HostValue::Map(values) => {
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InteractionRejected,
                        format!("a {kind} nesting exceeded {} levels", limits.max_depth),
                    ));
                }
                if values.len() > limits.max_items {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InteractionRejected,
                        format!("a {kind} map exceeded {} entries", limits.max_items),
                    ));
                }
                for (key, child) in values {
                    if key.len() > limits.max_string_bytes {
                        return Err(RuntimeError::new(
                            RuntimeErrorCode::InteractionRejected,
                            format!(
                                "a {kind} map key exceeded {} bytes",
                                limits.max_string_bytes
                            ),
                        ));
                    }
                    stack.push((child, child_depth));
                }
            }
        }
    }
    payload.validate(limits).map_err(|error| {
        RuntimeError::new(
            RuntimeErrorCode::InteractionRejected,
            format!(
                "a {kind} payload exceeded value limits: {}",
                error.message()
            ),
        )
    })?;
    Ok(())
}
