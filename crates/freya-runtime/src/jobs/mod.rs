//! Generic background job primitive (`job/v1`).
//!
//! This module owns the runtime's application-independent background job
//! service: a versioned owned [`JobSpec`] / [`JobReceipt`] / [`JobRecord`] /
//! [`JobSummary`] / [`JobFailure`] contract, an opaque non-zero [`JobId`], a
//! closed [`JobState`] lifecycle, a bounded per-instance scheduler and the
//! lifecycle revocation rules for plugin activations and app instances.
//!
//! The primitive is generic platform infrastructure. It carries no chat,
//! persona, agent-loop or subagent semantics: subagent orchestration remains a
//! Lua plugin/package built on top of generic runtime primitives such as this
//! one.
//!
//! # Lifecycle and authority
//!
//! A job is accepted only for a live caller binding: either a host
//! [`RuntimeHandle`](crate::RuntimeHandle) operation naming a live app instance
//! and active plugin, or a Lua call whose Rust-owned
//! [`CallContext`](crate::CallContext) resolves to a live app instance, active
//! plugin activation generation and kernel scope. The runtime binds the job to
//! that instance, plugin identity, activation generation and kernel scope and
//! allocates a process-wide unique [`JobId`] that is never reused.
//!
//! The closed state machine is
//! `queued -> running -> succeeded | failed | cancelled`, with
//! `queued -> cancelled` and `running -> cancelling -> cancelled` when
//! cancellation is requested. A submission is accepted into a bounded active
//! table (`DEFAULT_JOB_CAPACITY`); at most `DEFAULT_JOB_CONCURRENCY` jobs of one
//! instance execute at once and at most `DEFAULT_RETAINED_TERMINAL_JOBS`
//! terminal records are retained, evicting the oldest terminal record first.
//! Exceeding the active capacity rejects with
//! [`RuntimeErrorCode::JobFull`](crate::RuntimeErrorCode::JobFull); invalid or
//! oversized specs, foreign/stale/revoked bindings and forged identities reject
//! fail-closed with
//! [`RuntimeErrorCode::JobRejected`](crate::RuntimeErrorCode::JobRejected).
//!
//! Caller-bound Lua operations (`status`, `cancel`, `list`, `wait`) validate
//! that the job belongs to the exact live app instance, plugin identity and
//! activation generation; a forged, foreign, cross-instance, stale, revoked or
//! terminal-incompatible job identity fails closed. Host operations on an
//! unknown, evicted or foreign-runtime job identity report
//! [`RuntimeErrorCode::JobNotFound`](crate::RuntimeErrorCode::JobNotFound).
//!
//! # Execution, cancellation and isolation
//!
//! Submitting never blocks the calling realm owner thread or a presentation
//! thread and never runs Lua or host work inline: the coordinator queues a
//! bounded work closure and the runtime moves it to the Tokio host executor
//! when a concurrency slot is free. A Lua job's work is its one-shot callback
//! invoked later on the owning realm owner thread; the callback value stays in
//! the owning realm registry and is released when the job settles or is
//! cancelled while queued. A host job supplies a [`JobWorkFuture`] closure
//! that receives a [`JobContext`] and the bounded input value.
//!
//! Cancellation is cooperative and prompt:
//!
//! - cancelling a queued job removes it before any work runs and drops its
//!   closure, releasing the realm callback;
//! - cancelling a running job transitions it to `cancelling`, signals its
//!   [`Cancellation`](crate::Cancellation) token (observed by host calls made
//!   inside the work) and the supervising task races the work future against
//!   cancellation, settling `cancelled` even when the future does not poll the
//!   token; a Lua callback already executing cannot be preempted and stops at
//!   its next bounded check or instruction budget, and its late result is
//!   ignored;
//! - cancellation is idempotent: a second cancel of a cancelling or terminal
//!   job returns `false`.
//!
//! A failed or panicking job settles that job as `failed` with a bounded
//! [`JobFailure`] (`CALLBACK_FAILED`, `VALUE_INVALID`, `VALUE_LIMIT_EXCEEDED`,
//! `REALM_CLOSED`, `JOB_PANICKED`, ...) without disturbing unrelated jobs,
//! plugins or realms. A succeeded or failed job's terminal record carries the
//! owned result or failure; a cancelled job settles waiters with
//! [`RuntimeErrorCode::JobCancelled`](crate::RuntimeErrorCode::JobCancelled).
//! Dropping a [`JobHandle`] or a wait future stops only observing; the job
//! continues under the coordinator and leaks no runtime state.
//!
//! Plugin unload or reload generation change, app instance stop, abort or
//! dropped start, and runtime shutdown cancel and revoke every affected job,
//! wake waiters with structured cancellation and remove active and terminal
//! table entries. A revoked activation generation rejects later submissions.
//!
//! # Durable facts
//!
//! Every accepted job owns the durable `eventlog/v1` stream `job:<n>` (the
//! [`JobId`] spelling). Its entries use the closed existing
//! `workflow_transition` semantic kind with closed `job/v1` state labels:
//! `none -> queued` for accepted submission (payload includes the bounded
//! input), `queued -> running`, `running -> cancelling` and the terminal
//! transition to `succeeded`, `failed` or `cancelled`. The bounded payload
//! envelope is a [`HostValue`](crate::HostValue) map carrying `protocol`,
//! `job_id`, `app`, `instance`, `plugin`, `generation`, `scope`, `label`,
//! `state`, plus `input` on acceptance, `result` on success and
//! `{ code, message }` under `error` on failure. No core event log kind is
//! added and no token/progress delta is logged.
//!
//! Acceptance is fail-closed with the durable append: when recording the
//! `queued` fact fails, the submission is rejected (its structured event log
//! error is returned) and no job becomes reachable. Later state-transition
//! appends are best-effort: a failed append never blocks, retries into a
//! duplicate transition or aborts cancellation, failure or shutdown. Durable
//! records remain readable through the host event log read APIs after the
//! instance stops or the runtime is recreated over a file-backed store.
//! Persisted records are data only and never grant authority.
//!
//! # Lua SDK
//!
//! The immutable `freya.jobs` module exposes `submit(spec)` (`{ label, input?,
//! run }` returning `{ job_id, state, label }`), `status(job_id)`,
//! `cancel(job_id)`, `list()` and the awaitable `wait(job_id)`. Every call
//! requires the Rust-owned host call context; a missing context reports
//! `HOST_UNAVAILABLE`. `wait` must run inside a tracked `freya.async` task and
//! suspends through the host continuation seam without blocking the realm
//! owner thread. The terminal record map carries `protocol`, `job_id`,
//! `instance`, `plugin`, `generation`, `label`, `state`, plus `value` for a
//! succeeded job and `error = { code, message }` for a failed job; a cancelled
//! job raises `JOB_CANCELLED`. The host [`HostDispatcher`](crate::HostDispatcher)
//! default methods report `HOST_UNAVAILABLE` when a host does not implement
//! jobs.

mod coordinator;
mod protocol;

#[cfg(test)]
mod tests;

pub(crate) use coordinator::{
    job_not_found, job_receipt_value, job_record_value, job_rejected, job_summaries_value,
    wait_for_outcome, JobCoordinator, JobExecutionOutcome, JobWaitStart, JobWork, StartedJob,
    DEFAULT_JOB_CAPACITY, DEFAULT_JOB_CONCURRENCY, DEFAULT_RETAINED_TERMINAL_JOBS,
};
pub use coordinator::{JobContext, JobHandle, JobLimits, JobWorkFuture};
pub use protocol::{
    JobFailure, JobId, JobProtocolVersion, JobReceipt, JobRecord, JobSpec, JobState, JobSummary,
};
