//! Runtime-owned job table, bounded scheduler and lifecycle revocation.
//!
//! Every app instance owns one [`JobCoordinator`]. It is the single authority
//! table for that instance's background jobs: it issues process-wide unique
//! non-zero opaque [`JobId`] values, enforces bounded active capacity,
//! concurrency and terminal retention, records semantic lifecycle facts in the
//! runtime's durable `EventLogService`, settles waiters exactly once and
//! cancels and removes work when a job is cancelled or its plugin activation
//! generation or app instance lifecycle ends.
//!
//! The coordinator never runs Lua, polls or awaits. It stores bounded work
//! closures until a slot is available; the runtime's host executor drives the
//! returned futures outside the coordinator lock. A queued job's closure holds
//! the owning realm's one-shot work callback and releases it when the closure
//! is dropped, so cancelling queued work never leaves a stale callback entry.
//!
//! # Durable facts
//!
//! Each job owns the durable stream `job:<id>` (the [`JobId`] spelling) whose
//! entries use the closed `eventlog/v1` `workflow_transition` kind with closed
//! `job/v1` state labels and a bounded runtime payload envelope:
//!
//! - accepted submission: `from` `none`, `to` `queued`, payload carries the
//!   protocol version, job, instance, plugin, generation, scope, label, state
//!   and input;
//! - execution start: `from` `queued`, `to` `running`, same envelope without
//!   the input;
//! - cancellation request for running work: `from` `running`, `to`
//!   `cancelling`;
//! - terminal transition: `from` the previous state, `to` `succeeded`,
//!   `failed` or `cancelled`, with the bounded result value or
//!   `{ code, message }` failure envelope when present.
//!
//! The accepted-submission append is fail-closed: a rejected event log append
//! rejects the submission without registering a job. Later state-transition
//! appends are best-effort once a job is accepted: a failed append never
//! aborts, retries into a duplicate transition or blocks cancellation or
//! shutdown, and the in-memory lifecycle still completes. Persisted facts are
//! data only and never grant authority; every operation revalidates live
//! runtime state.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use freya_kernel::{Generation, KernelName, PluginId, ScopeId};
use freya_lua_host::{Cancellation, HostValue, ValueLimits};
use tokio::sync::watch;

use crate::durable::{append_job_transition, EventLogService};
use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::AppInstanceId;
use crate::jobs::protocol::{
    validate_job_label, validate_job_value, JobFailure, JobId, JobProtocolVersion, JobReceipt,
    JobRecord, JobSpec, JobState, JobSummary,
};

/// Default maximum number of non-terminal jobs held by one app instance.
pub(crate) const DEFAULT_JOB_CAPACITY: usize = 32;

/// Default maximum number of jobs executing concurrently in one app instance.
pub(crate) const DEFAULT_JOB_CONCURRENCY: usize = 4;

/// Default maximum number of terminal job records retained per app instance.
pub(crate) const DEFAULT_RETAINED_TERMINAL_JOBS: usize = 64;

/// Process-wide source of job identities.
///
/// The counter starts at one so an identity is never zero, and it only moves
/// forward, so a retired identity is never allocated again.
static NEXT_JOB: AtomicU64 = AtomicU64::new(1);

/// Capacity, concurrency and retention limits for background jobs.
///
/// Every bound is explicit and non-zero. A full active table rejects a new
/// submission with [`RuntimeErrorCode::JobFull`] instead of blocking; the
/// concurrency bound limits how many jobs of one app instance execute at once;
/// the terminal retention bound evicts the oldest terminal record once
/// exceeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobLimits {
    max_active_jobs: usize,
    max_concurrent_jobs: usize,
    max_retained_terminal_jobs: usize,
}

impl JobLimits {
    /// Creates explicit job limits.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when any bound is zero.
    pub fn new(
        max_active_jobs: usize,
        max_concurrent_jobs: usize,
        max_retained_terminal_jobs: usize,
    ) -> Result<Self, RuntimeError> {
        let limits = Self {
            max_active_jobs,
            max_concurrent_jobs,
            max_retained_terminal_jobs,
        };
        limits.validate()?;
        Ok(limits)
    }

    /// Validates that every configured bound is enforceable.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when any bound is zero.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.max_active_jobs == 0
            || self.max_concurrent_jobs == 0
            || self.max_retained_terminal_jobs == 0
        {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "job active, concurrency and terminal retention limits must all be greater than zero",
            ));
        }
        Ok(())
    }

    /// Returns the maximum number of non-terminal jobs per app instance.
    pub const fn max_active_jobs(&self) -> usize {
        self.max_active_jobs
    }

    /// Returns the maximum number of concurrently running jobs per instance.
    pub const fn max_concurrent_jobs(&self) -> usize {
        self.max_concurrent_jobs
    }

    /// Returns the maximum number of retained terminal job records.
    pub const fn max_retained_terminal_jobs(&self) -> usize {
        self.max_retained_terminal_jobs
    }
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            max_active_jobs: DEFAULT_JOB_CAPACITY,
            max_concurrent_jobs: DEFAULT_JOB_CONCURRENCY,
            max_retained_terminal_jobs: DEFAULT_RETAINED_TERMINAL_JOBS,
        }
    }
}

/// The owned execution context a host work closure receives when its job
/// starts.
///
/// It carries only the runtime-assigned job correlation identity, owning app
/// instance, plugin, activation generation, kernel scope and the job's
/// cooperative cancellation token. It exposes no runtime state, Lua state,
/// executor/thread handle or frontend handle. A work closure observes
/// cancellation through [`JobContext::cancellation`] and the runtime also
/// races the returned future against cancellation.
#[derive(Clone)]
pub struct JobContext {
    job_id: JobId,
    instance_id: AppInstanceId,
    plugin_id: PluginId,
    generation: Generation,
    scope_id: ScopeId,
    cancellation: Cancellation,
}

impl JobContext {
    pub(crate) fn new(
        job_id: JobId,
        instance_id: AppInstanceId,
        plugin_id: PluginId,
        generation: Generation,
        scope_id: ScopeId,
        cancellation: Cancellation,
    ) -> Self {
        Self {
            job_id,
            instance_id,
            plugin_id,
            generation,
            scope_id,
            cancellation,
        }
    }

    /// Returns the job correlation identity.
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

    /// Returns the job's cooperative cancellation token.
    pub const fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }

    /// Returns whether cancellation was requested for this job.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}

impl std::fmt::Debug for JobContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JobContext")
            .field("job_id", &self.job_id)
            .field("instance_id", &self.instance_id)
            .field("plugin_id", &self.plugin_id)
            .field("generation", &self.generation)
            .field("scope_id", &self.scope_id)
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// The boxed future a job's bounded work returns.
///
/// The output is either the bounded [`HostValue`] result or a structured
/// bounded [`JobFailure`]. The runtime validates the result against the
/// runtime value limits before publishing it.
pub type JobWorkFuture =
    Pin<Box<dyn Future<Output = Result<HostValue, JobFailure>> + Send + 'static>>;

/// One bounded job work closure stored until the job starts.
pub(crate) type JobWork = Box<dyn FnOnce(JobContext, HostValue) -> JobWorkFuture + Send + 'static>;

/// One job that the coordinator moved to `Running` and that the runtime must
/// spawn on the host executor.
pub(crate) struct StartedJob {
    pub(crate) job_id: JobId,
    pub(crate) context: JobContext,
    pub(crate) input: HostValue,
    pub(crate) work: JobWork,
}

/// The terminal outcome of one executed job work.
#[derive(Debug)]
pub(crate) enum JobExecutionOutcome {
    Succeeded(HostValue),
    Failed(JobFailure),
    Cancelled,
}

/// The outcome observed by a job waiter.
#[derive(Clone, Debug)]
pub(crate) enum JobWaitOutcome {
    Pending,
    Settled(JobRecord),
    Cancelled(RuntimeError),
}

/// The initial observation returned when subscribing to a job's outcome.
#[derive(Debug)]
pub(crate) enum JobWaitStart {
    Waiting(watch::Receiver<JobWaitOutcome>),
    Settled(JobRecord),
    Cancelled(RuntimeError),
}

/// The requester's correlation handle for one accepted job.
///
/// A handle is created only by job submission. Dropping a handle or an
/// in-flight [`JobHandle::wait`] future never cancels the job: the coordinator
/// owns the job lifecycle, and an observer stops observing without leaking
/// runtime state. Cancellation is explicit through
/// [`JobHandle::cancel`] or
/// [`RuntimeHandle::cancel_job`](crate::RuntimeHandle::cancel_job), or follows
/// plugin activation and app instance lifecycle revocation.
pub struct JobHandle {
    job_id: JobId,
    coordinator: Weak<JobCoordinator>,
    outcome: watch::Receiver<JobWaitOutcome>,
}

impl JobHandle {
    /// Returns the runtime-assigned job identity.
    pub const fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Requests cancellation of this job through its owning coordinator.
    ///
    /// Returns whether a live queued or running job was newly cancelled.
    /// Cancelling an already cancelling or terminal job returns `false`. A job
    /// whose owning coordinator was dropped reports
    /// [`RuntimeErrorCode::JobNotFound`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::JobNotFound`] when the job is no longer
    /// held by its owning coordinator.
    pub fn cancel(&self) -> Result<bool, RuntimeError> {
        let coordinator = self.coordinator.upgrade().ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::JobNotFound,
                format!("job {} is no longer held by its runtime", self.job_id),
            )
        })?;
        coordinator.cancel_host(self.job_id)
    }

    /// Waits for this job's terminal outcome.
    ///
    /// A succeeded or failed job yields its owned terminal [`JobRecord`]. A
    /// job cancelled by its owner, its plugin activation generation or the app
    /// instance lifecycle yields [`RuntimeErrorCode::JobCancelled`]. The wait
    /// parks on the coordinator's watch signal without polling. Dropping the
    /// returned future only stops observing; the job continues under the
    /// coordinator and no runtime state is leaked.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::JobCancelled`] when the job was cancelled
    /// by its owner, plugin activation generation or app instance lifecycle,
    /// or when the observation channel closed before a terminal record.
    pub async fn wait(self) -> Result<JobRecord, RuntimeError> {
        wait_for_outcome(self.outcome).await
    }
}

impl std::fmt::Debug for JobHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JobHandle")
            .field("job_id", &self.job_id)
            .finish_non_exhaustive()
    }
}

struct ActiveJob {
    record: JobRecord,
    cancellation: Cancellation,
    wait_sender: watch::Sender<JobWaitOutcome>,
    work: Option<JobWork>,
    input: Option<HostValue>,
    started: bool,
}

#[derive(Default)]
struct JobTable {
    active: BTreeMap<JobId, ActiveJob>,
    queue: VecDeque<JobId>,
    terminal: BTreeMap<JobId, JobRecord>,
    terminal_order: VecDeque<JobId>,
    /// Exact revoked activation generations per plugin. A late submission bound
    /// to one of these generations is rejected, so a delayed activation cannot
    /// register a job after its revocation effect ran. A failed staged reload
    /// rollback tombstones only its own generation and never affects the
    /// still-serving previous generation.
    revoked_generations: BTreeMap<PluginId, BTreeSet<Generation>>,
    latest_generations: BTreeMap<PluginId, Generation>,
    closed: bool,
}

/// The runtime-owned background job table for one app instance.
pub(crate) struct JobCoordinator {
    instance_id: AppInstanceId,
    app_id: KernelName,
    scope_id: ScopeId,
    limits: JobLimits,
    value_limits: ValueLimits,
    event_log: Arc<EventLogService>,
    state: Mutex<JobTable>,
}

impl JobCoordinator {
    /// Creates an empty job table for one app instance.
    pub(crate) fn new(
        instance_id: AppInstanceId,
        app_id: KernelName,
        scope_id: ScopeId,
        limits: JobLimits,
        value_limits: ValueLimits,
        event_log: Arc<EventLogService>,
    ) -> Self {
        Self {
            instance_id,
            app_id,
            scope_id,
            limits,
            value_limits,
            event_log,
            state: Mutex::new(JobTable::default()),
        }
    }

    /// Submits one bounded job and appends its accepted `queued` durable fact.
    ///
    /// Acceptance is fail-closed with durable persistence: when the event log
    /// append fails, the submission is rejected and no active entry, sequence
    /// or queued state remains. The returned handle owns only a weak
    /// coordinator reference and a watch receiver.
    pub(crate) fn submit(
        self: &Arc<Self>,
        plugin: PluginId,
        generation: Generation,
        spec: JobSpec,
        work: JobWork,
    ) -> Result<(JobReceipt, JobHandle), RuntimeError> {
        let (label, input) = spec.into_parts();
        validate_job_label(&label)?;
        validate_job_value(&input, &self.value_limits, "job input")?;
        let mut state = lock(&self.state);
        if state.closed {
            return Err(job_rejected(
                "the app instance job table is closed and rejects new jobs",
            ));
        }
        if state.is_revoked(&plugin, generation) {
            return Err(job_rejected(format!(
                "plugin {plugin} generation {generation} is revoked and cannot submit jobs"
            )));
        }
        if state.active.len() >= self.limits.max_active_jobs {
            return Err(RuntimeError::new(
                RuntimeErrorCode::JobFull,
                format!(
                    "the app instance active job capacity of {} is exhausted",
                    self.limits.max_active_jobs
                ),
            ));
        }
        state.note_live_generation(&plugin, generation);
        let job_id = allocate_job();
        let record = JobRecord::queued(
            job_id,
            self.instance_id.clone(),
            plugin.clone(),
            generation,
            self.scope_id,
            label.clone(),
        );
        let payload = self.transition_payload(&record, Some(&input));
        let _queued = append_job_transition(
            &self.event_log,
            &self.instance_id,
            &job_id,
            "none",
            JobState::Queued.as_str(),
            payload,
        )?;
        let (wait_sender, _unused) = watch::channel(JobWaitOutcome::Pending);
        let receiver = wait_sender.subscribe();
        let _previous = state.active.insert(
            job_id,
            ActiveJob {
                record: record.clone(),
                cancellation: Cancellation::new(),
                wait_sender,
                work: Some(work),
                input: Some(input),
                started: false,
            },
        );
        state.queue.push_back(job_id);
        let receipt = JobReceipt::new(job_id, self.instance_id.clone(), plugin, generation, label);
        let handle = JobHandle {
            job_id,
            coordinator: Arc::downgrade(self),
            outcome: receiver,
        };
        Ok((receipt, handle))
    }

    /// Transitions up to the concurrency bound of queued jobs to `Running` and
    /// returns them for the runtime to spawn on the host executor.
    ///
    /// Each `queued -> running` durable fact append is best-effort once the job
    /// is accepted: a failed append never duplicates or blocks execution.
    pub(crate) fn start_ready(&self) -> Vec<StartedJob> {
        let mut state = lock(&self.state);
        let mut started = Vec::new();
        if state.closed {
            return started;
        }
        while state.running_count() < self.limits.max_concurrent_jobs {
            let Some(job_id) = state.queue.pop_front() else {
                break;
            };
            let Some(entry) = state.active.get_mut(&job_id) else {
                continue;
            };
            if entry.started || entry.record.state() != JobState::Queued {
                continue;
            }
            let (Some(work), Some(input)) = (entry.work.take(), entry.input.take()) else {
                continue;
            };
            entry.started = true;
            entry.record = entry.record.transitioned(JobState::Running, None, None);
            let record = entry.record.clone();
            let cancellation = entry.cancellation.clone();
            let job_id = record.job_id();
            let payload = self.transition_payload(&record, None);
            let _running = append_job_transition(
                &self.event_log,
                &self.instance_id,
                &job_id,
                JobState::Queued.as_str(),
                JobState::Running.as_str(),
                payload,
            );
            let context = JobContext::new(
                record.job_id(),
                self.instance_id.clone(),
                record.plugin_id().clone(),
                record.generation(),
                record.scope_id(),
                cancellation,
            );
            started.push(StartedJob {
                job_id: record.job_id(),
                context,
                input,
                work,
            });
        }
        started
    }

    /// Settles one started job with its bounded execution outcome.
    ///
    /// Every terminal transition appends its durable fact best-effort and
    /// wakes every waiter once. Terminal records are retained up to the
    /// configured bound, evicting the oldest terminal record first. A late
    /// settlement after cancellation, revocation or close is ignored.
    pub(crate) fn finish(&self, job_id: JobId, outcome: JobExecutionOutcome) {
        let mut state = lock(&self.state);
        if state.closed {
            return;
        }
        let Some(entry) = state.active.get(&job_id) else {
            return;
        };
        let previous = entry.record.state();
        let (next_state, result, failure, wait_outcome) = match outcome {
            JobExecutionOutcome::Succeeded(value) => {
                match validate_job_value(&value, &self.value_limits, "job result") {
                    Ok(()) => (JobState::Succeeded, Some(value), None, None),
                    Err(error) => {
                        let failure = JobFailure::bounded("VALUE_LIMIT_EXCEEDED", error.message());
                        (JobState::Failed, None, Some(failure), None)
                    }
                }
            }
            JobExecutionOutcome::Failed(failure) => (JobState::Failed, None, Some(failure), None),
            JobExecutionOutcome::Cancelled => (
                JobState::Cancelled,
                None,
                None,
                Some(job_cancelled(
                    job_id,
                    "the job was cancelled before it produced a result",
                )),
            ),
        };
        let Some(entry) = state.active.remove(&job_id) else {
            return;
        };
        let next_state = if entry.record.state() == JobState::Cancelling {
            JobState::Cancelled
        } else {
            next_state
        };
        let (result, failure, wait_outcome) = if next_state == JobState::Cancelled {
            (
                None,
                None,
                wait_outcome.or_else(|| {
                    Some(job_cancelled(
                        job_id,
                        "the job was cancelled before it produced a result",
                    ))
                }),
            )
        } else {
            (result, failure, wait_outcome)
        };
        let record = entry.record.transitioned(next_state, result, failure);
        let payload = self.transition_payload(&record, None);
        let _terminal = append_job_transition(
            &self.event_log,
            &self.instance_id,
            &job_id,
            previous.as_str(),
            next_state.as_str(),
            payload,
        );
        let _sent = match wait_outcome {
            Some(error) => entry
                .wait_sender
                .send_replace(JobWaitOutcome::Cancelled(error)),
            None => entry
                .wait_sender
                .send_replace(JobWaitOutcome::Settled(record.clone())),
        };
        state.retain_terminal(record, self.limits.max_retained_terminal_jobs);
    }

    /// Requests cancellation through the host path.
    ///
    /// Unknown, evicted and foreign-runtime jobs report
    /// [`RuntimeErrorCode::JobNotFound`]. Cancellation is idempotent: a job
    /// already cancelling or terminal returns `false`.
    pub(crate) fn cancel_host(&self, job_id: JobId) -> Result<bool, RuntimeError> {
        let mut state = lock(&self.state);
        if state.active.contains_key(&job_id) {
            return Ok(self.cancel_entry(&mut state, job_id));
        }
        if state.terminal.contains_key(&job_id) {
            return Ok(false);
        }
        Err(RuntimeError::new(
            RuntimeErrorCode::JobNotFound,
            format!("job {job_id} is unknown to this runtime"),
        ))
    }

    /// Requests cancellation through a caller-bound Lua path.
    ///
    /// Unknown, forged, foreign, stale and revoked identities reject with
    /// [`RuntimeErrorCode::JobRejected`]. A job owned by the caller that is
    /// already cancelling or terminal returns `false`.
    pub(crate) fn cancel_for_binding(
        &self,
        plugin: &PluginId,
        generation: Generation,
        job_id: JobId,
        reason: &'static str,
    ) -> Result<bool, RuntimeError> {
        let mut state = lock(&self.state);
        if state.is_revoked(plugin, generation) {
            return Err(job_rejected(
                "the caller plugin activation generation is revoked",
            ));
        }
        let owned = state
            .active
            .get(&job_id)
            .map(|entry| entry.record.is_bound_to(plugin, generation))
            .or_else(|| {
                state
                    .terminal
                    .get(&job_id)
                    .map(|record| record.is_bound_to(plugin, generation))
            });
        match owned {
            Some(true) => {}
            Some(false) | None => {
                return Err(job_rejected(format!(
                    "job {job_id} is not owned by the caller plugin activation"
                )))
            }
        }
        if state.active.contains_key(&job_id) {
            return Ok(self.cancel_entry_with_reason(&mut state, job_id, reason));
        }
        Ok(false)
    }

    fn cancel_entry(&self, state: &mut JobTable, job_id: JobId) -> bool {
        self.cancel_entry_with_reason(state, job_id, "the job was cancelled by its owner")
    }

    fn cancel_entry_with_reason(
        &self,
        state: &mut JobTable,
        job_id: JobId,
        reason: &'static str,
    ) -> bool {
        let Some(entry) = state.active.get(&job_id) else {
            return false;
        };
        match entry.record.state() {
            JobState::Queued => {
                let Some(entry) = state.active.remove(&job_id) else {
                    return false;
                };
                state.queue.retain(|queued| *queued != job_id);
                entry.cancellation.cancel();
                let record = entry.record.transitioned(JobState::Cancelled, None, None);
                let payload = self.transition_payload(&record, None);
                let _terminal = append_job_transition(
                    &self.event_log,
                    &self.instance_id,
                    &job_id,
                    JobState::Queued.as_str(),
                    JobState::Cancelled.as_str(),
                    payload,
                );
                let error = job_cancelled(job_id, reason);
                let _sent = entry
                    .wait_sender
                    .send_replace(JobWaitOutcome::Cancelled(error));
                drop(entry.work);
                state.retain_terminal(record, self.limits.max_retained_terminal_jobs);
                true
            }
            JobState::Running => {
                if let Some(entry) = state.active.get_mut(&job_id) {
                    if entry.record.state() != JobState::Running {
                        return false;
                    }
                    entry.record = entry.record.transitioned(JobState::Cancelling, None, None);
                    entry.cancellation.cancel();
                    let record = entry.record.clone();
                    let payload = self.transition_payload(&record, None);
                    let _cancelling = append_job_transition(
                        &self.event_log,
                        &self.instance_id,
                        &job_id,
                        JobState::Running.as_str(),
                        JobState::Cancelling.as_str(),
                        payload,
                    );
                }
                true
            }
            JobState::Cancelling | JobState::Succeeded | JobState::Failed | JobState::Cancelled => {
                false
            }
        }
    }

    /// Returns whether this coordinator holds the job in either its active or
    /// retained terminal table.
    pub(crate) fn has_job(&self, job_id: JobId) -> bool {
        let state = lock(&self.state);
        state.active.contains_key(&job_id) || state.terminal.contains_key(&job_id)
    }

    /// Returns one owned job record to the host regardless of owner.
    pub(crate) fn record_host(&self, job_id: JobId) -> Result<JobRecord, RuntimeError> {
        let state = lock(&self.state);
        if let Some(entry) = state.active.get(&job_id) {
            return Ok(entry.record.clone());
        }
        if let Some(record) = state.terminal.get(&job_id) {
            return Ok(record.clone());
        }
        Err(RuntimeError::new(
            RuntimeErrorCode::JobNotFound,
            format!("job {job_id} is unknown to this runtime"),
        ))
    }

    /// Returns one owned job record to a caller-bound Lua operation.
    pub(crate) fn record_for_binding(
        &self,
        plugin: &PluginId,
        generation: Generation,
        job_id: JobId,
    ) -> Result<JobRecord, RuntimeError> {
        let state = lock(&self.state);
        if state.is_revoked(plugin, generation) {
            return Err(job_rejected(
                "the caller plugin activation generation is revoked",
            ));
        }
        let record = state
            .active
            .get(&job_id)
            .map(|entry| entry.record.clone())
            .or_else(|| state.terminal.get(&job_id).cloned());
        match record {
            Some(record) if record.is_bound_to(plugin, generation) => Ok(record),
            Some(_) | None => Err(job_rejected(format!(
                "job {job_id} is not owned by the caller plugin activation"
            ))),
        }
    }

    /// Lists retained job summaries owned by one exact plugin generation.
    pub(crate) fn list_for_binding(
        &self,
        plugin: &PluginId,
        generation: Generation,
    ) -> Result<Vec<JobSummary>, RuntimeError> {
        let state = lock(&self.state);
        if state.is_revoked(plugin, generation) {
            return Err(job_rejected(
                "the caller plugin activation generation is revoked",
            ));
        }
        Ok(state
            .summaries()
            .into_iter()
            .filter(|summary| summary.plugin_id() == plugin && summary.generation() == generation)
            .collect())
    }

    /// Lists every retained job summary of this app instance.
    pub(crate) fn list(&self) -> Vec<JobSummary> {
        lock(&self.state).summaries()
    }

    /// Subscribes to a caller-bound job outcome for an awaitable Lua wait.
    pub(crate) fn subscribe_for_binding(
        &self,
        plugin: &PluginId,
        generation: Generation,
        job_id: JobId,
    ) -> Result<JobWaitStart, RuntimeError> {
        let state = lock(&self.state);
        if state.is_revoked(plugin, generation) {
            return Err(job_rejected(
                "the caller plugin activation generation is revoked",
            ));
        }
        if let Some(entry) = state.active.get(&job_id) {
            if !entry.record.is_bound_to(plugin, generation) {
                return Err(job_rejected(format!(
                    "job {job_id} is not owned by the caller plugin activation"
                )));
            }
            return Ok(JobWaitStart::Waiting(entry.wait_sender.subscribe()));
        }
        match state.terminal.get(&job_id) {
            Some(record) if record.is_bound_to(plugin, generation) => {
                Ok(wait_start_from_record(record))
            }
            Some(_) | None => Err(job_rejected(format!(
                "job {job_id} is not owned by the caller plugin activation"
            ))),
        }
    }

    /// Subscribes to a host job outcome by identity.
    pub(crate) fn subscribe_host(&self, job_id: JobId) -> Result<JobWaitStart, RuntimeError> {
        let state = lock(&self.state);
        if let Some(entry) = state.active.get(&job_id) {
            return Ok(JobWaitStart::Waiting(entry.wait_sender.subscribe()));
        }
        match state.terminal.get(&job_id) {
            Some(record) => Ok(wait_start_from_record(record)),
            None => Err(RuntimeError::new(
                RuntimeErrorCode::JobNotFound,
                format!("job {job_id} is unknown to this runtime"),
            )),
        }
    }

    /// Cancels and removes every job bound to one revoked plugin activation
    /// generation.
    ///
    /// Queued work is dropped (releasing its realm callback), running work is
    /// cancelled through its token and settles cancellation when its task
    /// unwinds, waiters wake with [`RuntimeErrorCode::JobCancelled`], and no
    /// active or retained terminal record of that generation remains. The
    /// revoked generation is tombstoned exactly: later submissions for that
    /// generation are rejected, while an older still-serving generation stays
    /// untouched when a failed staged reload rolls back a newer generation.
    pub(crate) fn revoke_plugin_generation(
        &self,
        plugin: &PluginId,
        generation: Generation,
        reason: &str,
    ) {
        let mut state = lock(&self.state);
        let revoked = state.revoked_generations.entry(plugin.clone()).or_default();
        let _inserted = revoked.insert(generation);
        // Keep a bounded recent history even for a package that reloads
        // repeatedly without ever submitting a job; older generations are
        // fenced by the runtime activation and the live-generation watermark.
        while revoked.len() > 16 {
            let _evicted = revoked.pop_first();
        }
        let affected: Vec<JobId> = state
            .active
            .iter()
            .filter(|(_, entry)| {
                entry.record.plugin_id() == plugin && entry.record.generation() == generation
            })
            .map(|(job_id, _)| *job_id)
            .collect();
        for job_id in affected {
            self.cancel_and_remove(&mut state, job_id, reason, false);
        }
        let stale: Vec<JobId> = state
            .terminal
            .iter()
            .filter(|(_, record)| record.plugin_id() == plugin && record.generation() == generation)
            .map(|(job_id, _)| *job_id)
            .collect();
        for job_id in stale {
            let _removed = state.terminal.remove(&job_id);
            state.terminal_order.retain(|queued| *queued != job_id);
        }
    }

    /// Cancels every active job and removes every record when the app instance
    /// stops, aborts or is dropped.
    ///
    /// Waiters wake with structured [`RuntimeErrorCode::JobCancelled`], queued
    /// and running work is cancelled, no active or terminal table entry
    /// remains and later submissions are rejected until the coordinator is
    /// dropped. Cancellation duplication is silent because the coordinator is
    /// closed.
    pub(crate) fn close(&self, reason: &str) {
        let mut state = lock(&self.state);
        if state.closed {
            return;
        }
        state.closed = true;
        let active: Vec<JobId> = state.active.keys().copied().collect();
        for job_id in active {
            self.cancel_and_remove(&mut state, job_id, reason, true);
        }
        state.queue.clear();
        state.terminal.clear();
        state.terminal_order.clear();
    }

    fn cancel_and_remove(&self, state: &mut JobTable, job_id: JobId, reason: &str, clearing: bool) {
        let Some(entry) = state.active.remove(&job_id) else {
            return;
        };
        state.queue.retain(|queued| *queued != job_id);
        entry.cancellation.cancel();
        let previous = entry.record.state();
        let record = entry.record.transitioned(JobState::Cancelled, None, None);
        if previous != JobState::Cancelled {
            let payload = self.transition_payload(&record, None);
            let _terminal = append_job_transition(
                &self.event_log,
                &self.instance_id,
                &job_id,
                previous.as_str(),
                JobState::Cancelled.as_str(),
                payload,
            );
        }
        let error = job_cancelled(job_id, reason);
        let _sent = entry
            .wait_sender
            .send_replace(JobWaitOutcome::Cancelled(error));
        drop(entry.work);
        if !clearing {
            state.retain_terminal(record, self.limits.max_retained_terminal_jobs);
        }
    }

    /// Builds the bounded runtime payload envelope for one job transition.
    fn transition_payload(&self, record: &JobRecord, input: Option<&HostValue>) -> HostValue {
        let mut payload = BTreeMap::new();
        let _previous = payload.insert(
            "protocol".to_owned(),
            HostValue::String(JobProtocolVersion::CURRENT.as_str().to_owned()),
        );
        let _previous = payload.insert(
            "job_id".to_owned(),
            HostValue::String(record.job_id().to_string()),
        );
        let _previous = payload.insert(
            "instance".to_owned(),
            HostValue::String(self.instance_id.as_str().to_owned()),
        );
        let _previous = payload.insert(
            "plugin".to_owned(),
            HostValue::String(record.plugin_id().as_str().to_owned()),
        );
        let _previous = payload.insert(
            "generation".to_owned(),
            HostValue::String(record.generation().to_string()),
        );
        let _previous = payload.insert(
            "scope".to_owned(),
            HostValue::String(record.scope_id().to_string()),
        );
        let _previous = payload.insert(
            "label".to_owned(),
            HostValue::String(record.label().to_owned()),
        );
        let _previous = payload.insert(
            "state".to_owned(),
            HostValue::String(record.state().as_str().to_owned()),
        );
        let _previous = payload.insert(
            "app".to_owned(),
            HostValue::String(self.app_id.as_str().to_owned()),
        );
        if let Some(input) = input {
            let _previous = payload.insert("input".to_owned(), input.clone());
        }
        if let Some(result) = record.result() {
            let _previous = payload.insert("result".to_owned(), result.clone());
        }
        if let Some(failure) = record.failure() {
            let _previous = payload.insert(
                "error".to_owned(),
                HostValue::map([
                    (
                        "code".to_owned(),
                        HostValue::String(failure.code().to_owned()),
                    ),
                    (
                        "message".to_owned(),
                        HostValue::String(failure.message().to_owned()),
                    ),
                ]),
            );
        }
        HostValue::Map(payload)
    }
}

impl Drop for JobCoordinator {
    fn drop(&mut self) {
        self.close("the runtime was dropped");
    }
}

impl JobTable {
    fn running_count(&self) -> usize {
        self.active.values().filter(|entry| entry.started).count()
    }

    fn is_revoked(&self, plugin: &PluginId, generation: Generation) -> bool {
        self.revoked_generations
            .get(plugin)
            .is_some_and(|revoked| revoked.contains(&generation))
            || self
                .latest_generations
                .get(plugin)
                .is_some_and(|latest| generation < *latest)
    }

    fn note_live_generation(&mut self, plugin: &PluginId, generation: Generation) {
        let latest = self
            .latest_generations
            .entry(plugin.clone())
            .or_insert(generation);
        if generation > *latest {
            *latest = generation;
        }
        let cutoff = *latest;
        let empty = match self.revoked_generations.get_mut(plugin) {
            Some(revoked) => {
                revoked.retain(|revoked_generation| *revoked_generation >= cutoff);
                revoked.is_empty()
            }
            None => false,
        };
        if empty {
            let _removed = self.revoked_generations.remove(plugin);
        }
    }

    fn retain_terminal(&mut self, record: JobRecord, max_retained: usize) {
        let job_id = record.job_id();
        let _previous = self.terminal.insert(job_id, record);
        if self.terminal_order.contains(&job_id) {
            return;
        }
        self.terminal_order.push_back(job_id);
        while self.terminal_order.len() > max_retained {
            if let Some(evicted) = self.terminal_order.pop_front() {
                let _removed = self.terminal.remove(&evicted);
            }
        }
    }

    fn summaries(&self) -> Vec<JobSummary> {
        let mut summaries: Vec<JobSummary> = self
            .active
            .values()
            .map(|entry| entry.record.summary())
            .chain(self.terminal.values().map(JobRecord::summary))
            .collect();
        summaries.sort_by_key(|summary| summary.job_id());
        summaries
    }
}

fn allocate_job() -> JobId {
    let sequence = NEXT_JOB.fetch_add(1, Ordering::Relaxed);
    JobId::from_raw(sequence)
}

fn wait_start_from_record(record: &JobRecord) -> JobWaitStart {
    if record.state() == JobState::Cancelled {
        return JobWaitStart::Cancelled(job_cancelled(
            record.job_id(),
            "the job was cancelled before it produced a result",
        ));
    }
    JobWaitStart::Settled(record.clone())
}

pub(crate) fn job_rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::JobRejected, message)
}

pub(crate) fn job_cancelled(job_id: JobId, reason: &str) -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorCode::JobCancelled,
        format!("job {job_id} was cancelled: {reason}"),
    )
}

pub(crate) fn job_not_found(job_id: JobId) -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorCode::JobNotFound,
        format!("job {job_id} is unknown to this runtime"),
    )
}

pub(crate) async fn wait_for_outcome(
    mut receiver: watch::Receiver<JobWaitOutcome>,
) -> Result<JobRecord, RuntimeError> {
    loop {
        let outcome = receiver.borrow_and_update().clone();
        match outcome {
            JobWaitOutcome::Pending => {
                if receiver.changed().await.is_err() {
                    let outcome = receiver.borrow().clone();
                    return match outcome {
                        JobWaitOutcome::Pending => Err(RuntimeError::new(
                            RuntimeErrorCode::JobCancelled,
                            "the job closed without a terminal record",
                        )),
                        JobWaitOutcome::Settled(record) => Ok(record),
                        JobWaitOutcome::Cancelled(error) => Err(error),
                    };
                }
            }
            JobWaitOutcome::Settled(record) => return Ok(record),
            JobWaitOutcome::Cancelled(error) => return Err(error),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Shapes one job receipt as the bounded Lua-facing receipt map.
pub(crate) fn job_receipt_value(receipt: &JobReceipt) -> HostValue {
    HostValue::map([
        (
            "protocol".to_owned(),
            HostValue::String(receipt.protocol().as_str().to_owned()),
        ),
        (
            "job_id".to_owned(),
            HostValue::String(receipt.job_id().to_string()),
        ),
        (
            "instance".to_owned(),
            HostValue::String(receipt.instance_id().as_str().to_owned()),
        ),
        (
            "plugin".to_owned(),
            HostValue::String(receipt.plugin_id().as_str().to_owned()),
        ),
        (
            "generation".to_owned(),
            HostValue::String(receipt.generation().to_string()),
        ),
        (
            "label".to_owned(),
            HostValue::String(receipt.label().to_owned()),
        ),
        (
            "state".to_owned(),
            HostValue::String(receipt.state().as_str().to_owned()),
        ),
    ])
}

/// Shapes one job record as the bounded Lua-facing record map.
pub(crate) fn job_record_value(record: &JobRecord) -> HostValue {
    let mut fields = BTreeMap::new();
    let _previous = fields.insert(
        "protocol".to_owned(),
        HostValue::String(record.protocol().as_str().to_owned()),
    );
    let _previous = fields.insert(
        "job_id".to_owned(),
        HostValue::String(record.job_id().to_string()),
    );
    let _previous = fields.insert(
        "instance".to_owned(),
        HostValue::String(record.instance_id().as_str().to_owned()),
    );
    let _previous = fields.insert(
        "plugin".to_owned(),
        HostValue::String(record.plugin_id().as_str().to_owned()),
    );
    let _previous = fields.insert(
        "generation".to_owned(),
        HostValue::String(record.generation().to_string()),
    );
    let _previous = fields.insert(
        "scope".to_owned(),
        HostValue::String(record.scope_id().to_string()),
    );
    let _previous = fields.insert(
        "label".to_owned(),
        HostValue::String(record.label().to_owned()),
    );
    let _previous = fields.insert(
        "state".to_owned(),
        HostValue::String(record.state().as_str().to_owned()),
    );
    if let Some(result) = record.result() {
        let _previous = fields.insert("value".to_owned(), result.clone());
    }
    if let Some(failure) = record.failure() {
        let _previous = fields.insert(
            "error".to_owned(),
            HostValue::map([
                (
                    "code".to_owned(),
                    HostValue::String(failure.code().to_owned()),
                ),
                (
                    "message".to_owned(),
                    HostValue::String(failure.message().to_owned()),
                ),
            ]),
        );
    }
    HostValue::Map(fields)
}

/// Shapes bounded job summaries as the Lua-facing summary array.
pub(crate) fn job_summaries_value(summaries: &[JobSummary]) -> HostValue {
    HostValue::Array(
        summaries
            .iter()
            .map(|summary| {
                HostValue::map([
                    (
                        "protocol".to_owned(),
                        HostValue::String(summary.protocol().as_str().to_owned()),
                    ),
                    (
                        "job_id".to_owned(),
                        HostValue::String(summary.job_id().to_string()),
                    ),
                    (
                        "instance".to_owned(),
                        HostValue::String(summary.instance_id().as_str().to_owned()),
                    ),
                    (
                        "plugin".to_owned(),
                        HostValue::String(summary.plugin_id().as_str().to_owned()),
                    ),
                    (
                        "generation".to_owned(),
                        HostValue::String(summary.generation().to_string()),
                    ),
                    (
                        "label".to_owned(),
                        HostValue::String(summary.label().to_owned()),
                    ),
                    (
                        "state".to_owned(),
                        HostValue::String(summary.state().as_str().to_owned()),
                    ),
                ])
            })
            .collect(),
    )
}
