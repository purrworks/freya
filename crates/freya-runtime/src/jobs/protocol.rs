//! Versioned (`job/v1`) generic background job DTOs.
//!
//! This module defines the owned, application-independent contract for a
//! generic background job: a protocol version marker, an opaque non-zero
//! [`JobId`], a closed [`JobState`] lifecycle vocabulary, the bounded
//! [`JobSpec`] submission, the bounded [`JobFailure`] error, the immutable
//! [`JobRecord`] and [`JobSummary`] views and the [`JobReceipt`] returned when
//! a job is accepted.
//!
//! Every value is plain owned Rust data. No Lua state, runtime context, kernel
//! handle, capability object, executor/thread handle or frontend handle
//! crosses this contract, and the runtime never assigns agent, chat or
//! subagent semantics to a job. A job is generic background work bound to one
//! live app instance, plugin activation generation and kernel scope; subagent
//! orchestration remains a Lua plugin/package built on generic primitives.

use std::fmt;

use freya_kernel::{Generation, PluginId, ScopeId};
use freya_lua_host::{HostValue, ValueLimits};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;

/// Version of the background job protocol carried by receipts and records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobProtocolVersion {
    /// Version 1, spelled `job/v1` in diagnostics and documentation.
    V1,
}

impl JobProtocolVersion {
    /// The protocol version the runtime currently implements.
    pub const CURRENT: Self = Self::V1;

    /// Returns the stable protocol spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1 => "job/v1",
        }
    }
}

impl fmt::Display for JobProtocolVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Opaque, non-zero correlation identity of one background job.
///
/// The runtime allocates a process-wide unique monotonic identity when a job is
/// accepted and never reuses a retired identity. The identity is correlation
/// data only: it grants no authority, and every caller-bound operation
/// revalidates that the job belongs to the live app instance and plugin
/// activation generation resolved from the Rust-owned caller context. Zero is
/// reserved, so [`JobId::new`] rejects it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(u64);

impl JobId {
    /// Creates a job identity from a non-zero number.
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

impl fmt::Display for JobId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "job:{}", self.0)
    }
}

/// The closed generic lifecycle state of a background job.
///
/// The vocabulary describes only runtime supervision: acceptance into the
/// bounded queue, execution, cancellation request, normal completion, failure
/// and cancellation. The runtime never assigns planning, retrieval, subagent
/// or chat phases; an app or plugin that needs those represents them in its own
/// data or payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobState {
    /// Accepted and waiting for a bounded execution slot.
    Queued,
    /// Currently executing bounded work.
    Running,
    /// Cancellation was requested for running work and the runtime is
    /// unwinding it.
    Cancelling,
    /// The work completed successfully and produced a bounded result value.
    Succeeded,
    /// The work ended with a structured bounded failure.
    Failed,
    /// The work was cancelled before completion.
    Cancelled,
}

impl JobState {
    /// Returns the stable lowercase state spelling used by `job/v1`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Returns whether this state is terminal and accepts no further work.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A bounded job submission.
///
/// `label` is a required bounded plugin-defined label and `input` is bounded
/// [`HostValue`] data passed to the work callback. The runtime validates the
/// label and the input against the runtime value limits before a job is
/// accepted; the schema and meaning of `input` belong to the submitting plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct JobSpec {
    label: String,
    input: HostValue,
}

impl JobSpec {
    /// Maximum UTF-8 byte length of a job label.
    pub const MAX_LABEL_BYTES: usize = 128;

    /// Creates a job submission from a label and bounded input value.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::JobRejected`] when `label` is empty or
    /// longer than [`JobSpec::MAX_LABEL_BYTES`] UTF-8 bytes.
    pub fn new(label: impl Into<String>, input: HostValue) -> Result<Self, RuntimeError> {
        let label = label.into();
        validate_job_label(&label)?;
        Ok(Self { label, input })
    }

    /// Returns the bounded job label.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Returns the bounded job input.
    pub fn input(&self) -> &HostValue {
        &self.input
    }

    /// Consumes the submission and returns its label and input.
    pub fn into_parts(self) -> (String, HostValue) {
        (self.label, self.input)
    }
}

/// A bounded structured job failure.
///
/// `code` is a stable short classification such as `CALLBACK_FAILED`,
/// `VALUE_LIMIT_EXCEEDED` or `PANIC`, and `message` is a bounded human-readable
/// diagnostic. Neither field ever carries a Lua function, table, state or host
/// handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobFailure {
    code: String,
    message: String,
}

impl JobFailure {
    /// Maximum UTF-8 byte length of a job failure code.
    pub const MAX_CODE_BYTES: usize = 64;

    /// Maximum UTF-8 byte length of a job failure message.
    pub const MAX_MESSAGE_BYTES: usize = 512;

    /// Creates a structured job failure from a bounded code and message.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::JobRejected`] when `code` is empty or longer
    /// than [`JobFailure::MAX_CODE_BYTES`], or when `message` is empty or
    /// longer than [`JobFailure::MAX_MESSAGE_BYTES`] UTF-8 bytes.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Result<Self, RuntimeError> {
        let code = code.into();
        let message = message.into();
        if code.is_empty() || code.len() > Self::MAX_CODE_BYTES {
            return Err(job_rejected(format!(
                "a job failure code must be 1 to {} UTF-8 bytes",
                Self::MAX_CODE_BYTES
            )));
        }
        if message.is_empty() || message.len() > Self::MAX_MESSAGE_BYTES {
            return Err(job_rejected(format!(
                "a job failure message must be 1 to {} UTF-8 bytes",
                Self::MAX_MESSAGE_BYTES
            )));
        }
        Ok(Self { code, message })
    }

    /// Builds a failure from runtime or callback data, bounding both fields so
    /// a malformed or oversized diagnostic never rejects a settled job.
    pub(crate) fn bounded(code: &str, message: &str) -> Self {
        let code = bounded_text(code, Self::MAX_CODE_BYTES);
        let code = if code.is_empty() {
            "JOB_FAILED".to_owned()
        } else {
            code
        };
        let message = bounded_text(message, Self::MAX_MESSAGE_BYTES);
        let message = if message.is_empty() {
            "the job failed without a diagnostic".to_owned()
        } else {
            message
        };
        Self { code, message }
    }

    /// Returns the bounded failure code.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Returns the bounded human-readable failure message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// The immutable owned receipt returned when a job is accepted.
///
/// A receipt proves only that the runtime accepted the bounded submission into
/// its queue and recorded the durable `queued` fact. It carries no work,
/// callback, executor or lifecycle authority.
#[derive(Clone, Debug, PartialEq)]
pub struct JobReceipt {
    protocol: JobProtocolVersion,
    job_id: JobId,
    instance_id: AppInstanceId,
    plugin_id: PluginId,
    generation: Generation,
    label: String,
    state: JobState,
}

impl JobReceipt {
    pub(crate) fn new(
        job_id: JobId,
        instance_id: AppInstanceId,
        plugin_id: PluginId,
        generation: Generation,
        label: String,
    ) -> Self {
        Self {
            protocol: JobProtocolVersion::CURRENT,
            job_id,
            instance_id,
            plugin_id,
            generation,
            label,
            state: JobState::Queued,
        }
    }

    /// Returns the `job/v1` protocol version.
    pub const fn protocol(&self) -> JobProtocolVersion {
        self.protocol
    }

    /// Returns the runtime-assigned job identity.
    pub const fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Returns the owning app instance identity.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the owning plugin identity.
    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    /// Returns the owning plugin activation generation.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the bounded job label.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Returns the accepted state, always [`JobState::Queued`].
    pub const fn state(&self) -> JobState {
        self.state
    }
}

/// A bounded lightweight summary of one retained job.
///
/// Summaries are returned by listings and carry no input, result, error or
/// runtime handle. A summary is a point-in-time owned value; later state
/// transitions leave an already returned summary unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobSummary {
    protocol: JobProtocolVersion,
    job_id: JobId,
    instance_id: AppInstanceId,
    plugin_id: PluginId,
    generation: Generation,
    label: String,
    state: JobState,
}

impl JobSummary {
    /// Returns the `job/v1` protocol version.
    pub const fn protocol(&self) -> JobProtocolVersion {
        self.protocol
    }

    /// Returns the job identity.
    pub const fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Returns the owning app instance identity.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the owning plugin identity.
    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    /// Returns the owning plugin activation generation.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the bounded job label.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Returns the current closed job state.
    pub const fn state(&self) -> JobState {
        self.state
    }
}

/// The owned, immutable record of one retained job.
///
/// A record is a point-in-time copy. `result` is present only for a
/// [`JobState::Succeeded`] job and `failure` only for a [`JobState::Failed`]
/// job; a cancelled or non-terminal job carries neither. The record contains
/// no Lua state, runtime context, executor or frontend handle and persisted
/// copies grant no authority.
#[derive(Clone, Debug, PartialEq)]
pub struct JobRecord {
    protocol: JobProtocolVersion,
    job_id: JobId,
    instance_id: AppInstanceId,
    plugin_id: PluginId,
    generation: Generation,
    scope_id: ScopeId,
    label: String,
    state: JobState,
    result: Option<HostValue>,
    failure: Option<JobFailure>,
}

impl JobRecord {
    /// Creates the initial queued record for one accepted job.
    pub(crate) fn queued(
        job_id: JobId,
        instance_id: AppInstanceId,
        plugin_id: PluginId,
        generation: Generation,
        scope_id: ScopeId,
        label: String,
    ) -> Self {
        Self {
            protocol: JobProtocolVersion::CURRENT,
            job_id,
            instance_id,
            plugin_id,
            generation,
            scope_id,
            label,
            state: JobState::Queued,
            result: None,
            failure: None,
        }
    }

    /// Returns the `job/v1` protocol version.
    pub const fn protocol(&self) -> JobProtocolVersion {
        self.protocol
    }

    /// Returns the job identity.
    pub const fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Returns the owning app instance identity.
    pub fn instance_id(&self) -> &AppInstanceId {
        &self.instance_id
    }

    /// Returns the owning plugin identity.
    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    /// Returns the owning plugin activation generation.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the kernel scope identity the job is bound to.
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// Returns the bounded job label.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Returns the current closed job state.
    pub const fn state(&self) -> JobState {
        self.state
    }

    /// Returns the bounded result of a succeeded job.
    pub fn result(&self) -> Option<&HostValue> {
        self.result.as_ref()
    }

    /// Returns the structured failure of a failed job.
    pub fn failure(&self) -> Option<&JobFailure> {
        self.failure.as_ref()
    }

    /// Returns a bounded summary copy of the record.
    pub fn summary(&self) -> JobSummary {
        JobSummary {
            protocol: self.protocol,
            job_id: self.job_id,
            instance_id: self.instance_id.clone(),
            plugin_id: self.plugin_id.clone(),
            generation: self.generation,
            label: self.label.clone(),
            state: self.state,
        }
    }

    /// Returns whether this record belongs to one exact plugin activation
    /// generation.
    pub(crate) fn is_bound_to(&self, plugin: &PluginId, generation: Generation) -> bool {
        &self.plugin_id == plugin && self.generation == generation
    }

    /// Replaces the record state and terminal outcome for the next copy.
    pub(crate) fn transitioned(
        &self,
        state: JobState,
        result: Option<HostValue>,
        failure: Option<JobFailure>,
    ) -> Self {
        Self {
            state,
            result,
            failure,
            ..self.clone()
        }
    }
}

pub(crate) fn validate_job_label(label: &str) -> Result<(), RuntimeError> {
    if label.is_empty() || label.len() > JobSpec::MAX_LABEL_BYTES {
        return Err(job_rejected(format!(
            "a job label must be 1 to {} UTF-8 bytes",
            JobSpec::MAX_LABEL_BYTES
        )));
    }
    Ok(())
}

pub(crate) fn job_rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::JobRejected, message)
}

/// Validates a bounded runtime value without recursing on the caller stack.
pub(crate) fn validate_job_value(
    value: &HostValue,
    limits: &ValueLimits,
    what: &str,
) -> Result<(), RuntimeError> {
    let mut stack = vec![(value, 0usize)];
    while let Some((value, depth)) = stack.pop() {
        match value {
            HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => {}
            HostValue::Float(number) => {
                if !number.is_finite() {
                    return Err(job_rejected(format!("{what} number must be finite")));
                }
            }
            HostValue::String(text) => {
                if text.len() > limits.max_string_bytes {
                    return Err(job_rejected(format!(
                        "{what} string exceeded {} bytes",
                        limits.max_string_bytes
                    )));
                }
            }
            HostValue::Array(values) => {
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(job_rejected(format!(
                        "{what} nesting exceeded {} levels",
                        limits.max_depth
                    )));
                }
                if values.len() > limits.max_items {
                    return Err(job_rejected(format!(
                        "{what} array exceeded {} entries",
                        limits.max_items
                    )));
                }
                for child in values {
                    stack.push((child, child_depth));
                }
            }
            HostValue::Map(values) => {
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(job_rejected(format!(
                        "{what} nesting exceeded {} levels",
                        limits.max_depth
                    )));
                }
                if values.len() > limits.max_items {
                    return Err(job_rejected(format!(
                        "{what} map exceeded {} entries",
                        limits.max_items
                    )));
                }
                for (key, child) in values {
                    if key.len() > limits.max_string_bytes {
                        return Err(job_rejected(format!(
                            "{what} map key exceeded {} bytes",
                            limits.max_string_bytes
                        )));
                    }
                    stack.push((child, child_depth));
                }
            }
        }
    }
    value.validate(limits).map_err(|error| {
        job_rejected(format!("{what} exceeded value limits: {}", error.message()))
    })?;
    Ok(())
}

/// Truncates text to at most `max_bytes` on a UTF-8 boundary.
pub(crate) fn bounded_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_ids_are_non_zero_and_display_the_closed_spelling() {
        assert!(JobId::new(0).is_none());
        let id = match JobId::new(7) {
            Some(id) => id,
            None => panic!("a non-zero job id must be accepted"),
        };
        assert_eq!(id.value(), 7);
        assert_eq!(id.to_string(), "job:7");
    }

    #[test]
    fn job_states_use_the_closed_job_v1_spellings() {
        let states = [
            (JobState::Queued, "queued", false),
            (JobState::Running, "running", false),
            (JobState::Cancelling, "cancelling", false),
            (JobState::Succeeded, "succeeded", true),
            (JobState::Failed, "failed", true),
            (JobState::Cancelled, "cancelled", true),
        ];
        for (state, spelling, terminal) in states {
            assert_eq!(state.as_str(), spelling);
            assert_eq!(state.to_string(), spelling);
            assert_eq!(state.is_terminal(), terminal);
        }
        assert_eq!(JobProtocolVersion::CURRENT.as_str(), "job/v1");
    }

    #[test]
    fn job_specs_and_failures_reject_empty_or_oversized_bounds() {
        assert!(JobSpec::new("", HostValue::Null).is_err());
        assert!(JobSpec::new("x".repeat(JobSpec::MAX_LABEL_BYTES + 1), HostValue::Null).is_err());
        assert!(JobSpec::new("label", HostValue::Null).is_ok());
        assert!(JobFailure::new("", "message").is_err());
        assert!(JobFailure::new("CODE", "").is_err());
        assert!(JobFailure::new("x".repeat(JobFailure::MAX_CODE_BYTES + 1), "m").is_err());
        assert!(JobFailure::new("CODE", "x".repeat(JobFailure::MAX_MESSAGE_BYTES + 1)).is_err());
        let bounded = JobFailure::bounded("", &"é".repeat(800));
        assert!(!bounded.code().is_empty());
        assert!(bounded.message().len() <= JobFailure::MAX_MESSAGE_BYTES);
        assert!(bounded.message().ends_with("..."));
        assert!(bounded.message().is_char_boundary(bounded.message().len()));
    }

    #[test]
    fn job_values_enforce_runtime_value_limits() {
        let limits = ValueLimits::new(4, 16, 64);
        assert!(validate_job_value(&HostValue::String("x".repeat(64)), &limits, "input").is_ok());
        assert!(validate_job_value(&HostValue::String("x".repeat(65)), &limits, "input").is_err());
        assert!(validate_job_value(&HostValue::Float(f64::NAN), &limits, "input").is_err());
        let mut nested = HostValue::Null;
        for _ in 0..6 {
            nested = HostValue::Array(vec![nested]);
        }
        assert!(validate_job_value(&nested, &limits, "input").is_err());
        let total_values = ValueLimits {
            max_total_values: 2,
            ..ValueLimits::default()
        };
        assert!(validate_job_value(
            &HostValue::array([HostValue::Null, HostValue::Null]),
            &total_values,
            "input"
        )
        .is_err());
        let total_bytes = ValueLimits {
            max_total_string_bytes: 4,
            ..ValueLimits::default()
        };
        assert!(validate_job_value(
            &HostValue::array([
                HostValue::String("abc".to_owned()),
                HostValue::String("de".to_owned()),
            ]),
            &total_bytes,
            "input"
        )
        .is_err());
    }
}
