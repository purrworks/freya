//! Tracked Lua tasks and the coroutine continuation driver.
//!
//! Every `freya.async.spawn` call creates one Lua thread owned by the realm.
//! The realm owner thread is the only code that resumes a task coroutine; a
//! task yields only through the private await protocol and is resumed only by
//! a completion event for its exact wait id. The shared realm instruction
//! meter and the Lua memory limit cover every task resume, so a runaway
//! coroutine terminates the realm instead of wedging the owner thread.
//!
//! Task cancellation and realm teardown settle every pending host
//! continuation once and remove the task from the scheduler before the Lua
//! state can be dropped, so a late host completion never resumes disposed Lua
//! code.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use mlua::{Function, Lua, MultiValue, Table, Thread, UserData, Value};

use crate::bridge::{CallContext, HostDispatcher, HostEventEmission, HostInteractionRequest};
use crate::continuation::{AsyncWake, ContinuationOutcome, HostContinuation};
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::{classify_mlua_error, instruction_limit_error, InstructionMeter, SdkState};
use crate::stream::StreamCell;
use crate::value::{to_lua, HostValue};

/// A realm-local task identity.
pub(crate) type TaskId = u64;
/// A realm-local wait identity used to match a coroutine yield with one wake.
pub(crate) type WaitId = u64;

/// The private marker yielded by the `freya.async` await wrappers.
///
/// Lua code cannot construct this userdata, so a yield from a task without
/// the marker is rejected as a protocol violation.
pub(crate) struct AsyncMarker;

impl UserData for AsyncMarker {}

/// The private failure userdata delivered when a suspended await fails.
///
/// The Lua wrapper hands it to `raise_failure`, which re-raises the original
/// [`LuaHostError`] so the structured code survives a task resume.
pub(crate) struct AsyncFailure(pub(crate) LuaHostError);

impl UserData for AsyncFailure {}

/// The result of starting one potentially suspending operation.
pub(crate) enum AwaitStart {
    /// The operation completed immediately without yielding.
    Ready(MultiValue),
    /// The task suspended and waits for this wait id.
    Pending(WaitId),
}

/// The opaque userdata behind one Lua task handle.
pub(crate) struct LuaTaskHandle {
    pub(crate) state: Arc<SdkState>,
    pub(crate) cell: Arc<TaskCell>,
}

/// Lifecycle state reported by `task:status()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskStatus {
    Pending,
    Running,
    Waiting,
    Finished,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The terminal outcome of one task.
#[derive(Clone)]
pub(crate) enum TaskOutcome {
    Returned { results: Table, count: usize },
    Failed(LuaHostError),
    Cancelled,
}

/// The shared, handle-visible state of one task.
pub(crate) struct TaskCell {
    pub(crate) id: TaskId,
    state: Mutex<TaskCellState>,
}

struct TaskCellState {
    status: TaskStatus,
    outcome: Option<TaskOutcome>,
    cancel_requested: bool,
    joiners: Vec<TaskId>,
}

impl TaskCell {
    fn new(id: TaskId) -> Self {
        Self {
            id,
            state: Mutex::new(TaskCellState {
                status: TaskStatus::Pending,
                outcome: None,
                cancel_requested: false,
                joiners: Vec::new(),
            }),
        }
    }

    fn set_status(&self, status: TaskStatus) {
        lock(&self.state).status = status;
    }

    fn is_cancel_requested(&self) -> bool {
        lock(&self.state).cancel_requested
    }

    fn remove_joiner(&self, task_id: TaskId) {
        lock(&self.state)
            .joiners
            .retain(|joiner| *joiner != task_id);
    }

    /// Returns the status spelling exposed by `task:status()`.
    pub(crate) fn status_str(&self) -> &'static str {
        let state = lock(&self.state);
        if state.outcome.is_none() && state.cancel_requested {
            return "cancelling";
        }
        state.status.as_str()
    }

    fn outcome(&self) -> Option<TaskOutcome> {
        lock(&self.state).outcome.clone()
    }
}

struct TaskEntry {
    cell: Arc<TaskCell>,
    thread: Thread,
    initial_args: Option<(Table, usize)>,
    context: CallContext,
    state: TaskRunState,
    wait: Option<TaskWait>,
    scheduled: bool,
}

enum TaskRunState {
    Pending,
    Running,
    Waiting,
    Ready(ResumePayload),
}

enum TaskWait {
    Host {
        wait_id: WaitId,
        continuation: HostContinuation,
    },
    Join {
        wait_id: WaitId,
        target: Arc<TaskCell>,
    },
    StreamNext {
        wait_id: WaitId,
        stream: Arc<StreamCell>,
    },
    StreamPush {
        wait_id: WaitId,
        stream: Arc<StreamCell>,
    },
}

impl TaskWait {
    const fn wait_id(&self) -> WaitId {
        match self {
            Self::Host { wait_id, .. }
            | Self::Join { wait_id, .. }
            | Self::StreamNext { wait_id, .. }
            | Self::StreamPush { wait_id, .. } => *wait_id,
        }
    }
}

enum ResumePayload {
    Host(ContinuationOutcome),
    Cancelled(LuaHostError),
    Join { target: Arc<TaskCell> },
    StreamNext(Option<HostValue>),
    StreamPush(Result<(), LuaHostError>),
}

/// The realm-owned task scheduler.
pub(crate) struct TaskRuntime {
    max_tasks: usize,
    tasks: Mutex<BTreeMap<TaskId, TaskEntry>>,
    ready: Mutex<VecDeque<TaskId>>,
    current: Mutex<Option<TaskId>>,
    next_task: AtomicU64,
    next_wait: AtomicU64,
    wake: Arc<AsyncWake>,
}

impl TaskRuntime {
    pub(crate) fn new(max_tasks: usize, wake: Arc<AsyncWake>) -> Self {
        Self {
            max_tasks,
            tasks: Mutex::new(BTreeMap::new()),
            ready: Mutex::new(VecDeque::new()),
            current: Mutex::new(None),
            next_task: AtomicU64::new(1),
            next_wait: AtomicU64::new(1),
            wake,
        }
    }

    /// Returns the next task id so a failed load can roll back spawned tasks.
    pub(crate) fn next_mark(&self) -> TaskId {
        self.next_task.load(Ordering::Relaxed)
    }

    /// Returns the currently executing task, when called from a task.
    pub(crate) fn current_task(&self) -> Option<TaskId> {
        *lock(&self.current)
    }

    fn allocate_wait(&self) -> WaitId {
        self.next_wait.fetch_add(1, Ordering::Relaxed)
    }

    fn schedule(&self, entry: &mut TaskEntry, task_id: TaskId) {
        if !entry.scheduled {
            entry.scheduled = true;
            lock(&self.ready).push_back(task_id);
        }
    }

    /// Creates a tracked task coroutine and schedules its first step.
    pub(crate) fn spawn(
        &self,
        lua: &Lua,
        func: Function,
        args: MultiValue,
        context: CallContext,
    ) -> Result<Arc<TaskCell>, LuaHostError> {
        let mut tasks = lock(&self.tasks);
        if tasks.len() >= self.max_tasks {
            return Err(LuaHostError::new(
                LuaHostErrorCode::QueueFull,
                format!("the realm already has {} live tasks", self.max_tasks),
            ));
        }
        let id = self.next_task.fetch_add(1, Ordering::Relaxed);
        let thread = lua
            .create_thread(func)
            .map_err(|error| classify_mlua_error(error, LuaHostErrorCode::Internal))?;
        let args_table = lua
            .create_table()
            .map_err(|error| classify_mlua_error(error, LuaHostErrorCode::Internal))?;
        let count = args.len();
        for (index, value) in args.into_iter().enumerate() {
            args_table
                .set(index + 1, value)
                .map_err(|error| classify_mlua_error(error, LuaHostErrorCode::Internal))?;
        }
        let cell = Arc::new(TaskCell::new(id));
        let entry = TaskEntry {
            cell: Arc::clone(&cell),
            thread,
            initial_args: Some((args_table, count)),
            context,
            state: TaskRunState::Pending,
            wait: None,
            scheduled: true,
        };
        let _previous = tasks.insert(id, entry);
        lock(&self.ready).push_back(id);
        Ok(cell)
    }

    /// Requests cancellation of one task.
    ///
    /// Cancelling a task also cancels the cancellation token captured in its
    /// [`CallContext`], so an in-flight host task (an approval interaction,
    /// job wait or event emission) observes the cancellation and releases its
    /// pending host resources instead of waiting for lifecycle revocation.
    pub(crate) fn cancel(&self, cell: &Arc<TaskCell>) -> bool {
        let task_id = cell.id;
        let mut wait_cleanup = None;
        let mut finish_pending = false;
        let mut cancel_only = false;
        let context;
        {
            let mut tasks = lock(&self.tasks);
            let Some(entry) = tasks.get_mut(&task_id) else {
                return false;
            };
            {
                let mut cell_state = lock(&cell.state);
                if cell_state.outcome.is_some() || cell_state.cancel_requested {
                    return false;
                }
                cell_state.cancel_requested = true;
            }
            context = entry.context.clone();
            match std::mem::replace(&mut entry.state, TaskRunState::Running) {
                TaskRunState::Pending => {
                    finish_pending = true;
                }
                TaskRunState::Running => {
                    cancel_only = true;
                }
                TaskRunState::Waiting => {
                    wait_cleanup = entry.wait.take();
                    entry.state = TaskRunState::Ready(ResumePayload::Cancelled(task_cancelled()));
                    entry.cell.set_status(TaskStatus::Waiting);
                    self.schedule(entry, task_id);
                }
                TaskRunState::Ready(payload) => {
                    wait_cleanup = entry.wait.take();
                    let _previous = payload;
                    entry.state = TaskRunState::Ready(ResumePayload::Cancelled(task_cancelled()));
                    self.schedule(entry, task_id);
                }
            }
        }
        context.cancellation().cancel();
        if cancel_only {
            return true;
        }
        if finish_pending {
            self.finish_task(task_id, TaskOutcome::Cancelled);
            return true;
        }
        if let Some(wait) = wait_cleanup {
            match wait {
                TaskWait::Host { continuation, .. } => {
                    let _settled = continuation.cancel();
                }
                TaskWait::Join { target, .. } => target.remove_joiner(task_id),
                TaskWait::StreamNext { stream, .. } => stream.remove_consumer(task_id),
                TaskWait::StreamPush { stream, .. } => stream.remove_producer(task_id),
            }
        }
        true
    }

    /// Starts one `freya.async.sleep(ms)` operation.
    pub(crate) fn start_sleep(
        &self,
        dispatcher: &Arc<dyn HostDispatcher>,
        delay_ms: u64,
    ) -> Result<AwaitStart, LuaHostError> {
        let current_id = self.current_task().ok_or_else(async_outside_task)?;
        let wait_id = self.allocate_wait();
        let continuation = HostContinuation::new(current_id, wait_id, Arc::clone(&self.wake));
        let context = {
            let mut tasks = lock(&self.tasks);
            let Some(entry) = tasks.get_mut(&current_id) else {
                return Err(async_outside_task());
            };
            if entry.cell.is_cancel_requested() {
                return Err(task_cancelled());
            }
            entry.wait = Some(TaskWait::Host {
                wait_id,
                continuation: continuation.clone(),
            });
            entry.state = TaskRunState::Waiting;
            entry.cell.set_status(TaskStatus::Waiting);
            entry.context.clone()
        };
        match dispatcher.schedule_timer(delay_ms, continuation, &context) {
            Ok(()) => Ok(AwaitStart::Pending(wait_id)),
            Err(error) => {
                let mut tasks = lock(&self.tasks);
                if let Some(entry) = tasks.get_mut(&current_id) {
                    let matches = matches!(
                        &entry.wait,
                        Some(TaskWait::Host { wait_id: stored, .. }) if *stored == wait_id
                    );
                    if matches {
                        entry.wait = None;
                        entry.state = TaskRunState::Running;
                        entry.cell.set_status(TaskStatus::Running);
                    }
                }
                Err(error)
            }
        }
    }

    /// Starts one `freya.approval.request(request)` operation.
    ///
    /// The current task suspends on a host continuation and the dispatcher
    /// registers the pending interaction bound to the task's Rust-owned
    /// [`CallContext`]. A dispatcher error fails the request immediately and
    /// restores the task to `Running` without leaving a wait behind.
    pub(crate) fn start_interaction(
        &self,
        dispatcher: &Arc<dyn HostDispatcher>,
        request: HostInteractionRequest,
    ) -> Result<AwaitStart, LuaHostError> {
        let current_id = self.current_task().ok_or_else(async_outside_task)?;
        let wait_id = self.allocate_wait();
        let continuation = HostContinuation::new(current_id, wait_id, Arc::clone(&self.wake));
        let context = {
            let mut tasks = lock(&self.tasks);
            let Some(entry) = tasks.get_mut(&current_id) else {
                return Err(async_outside_task());
            };
            if entry.cell.is_cancel_requested() {
                return Err(task_cancelled());
            }
            entry.wait = Some(TaskWait::Host {
                wait_id,
                continuation: continuation.clone(),
            });
            entry.state = TaskRunState::Waiting;
            entry.cell.set_status(TaskStatus::Waiting);
            entry.context.clone()
        };
        match dispatcher.request_interaction(request, continuation, &context) {
            Ok(()) => Ok(AwaitStart::Pending(wait_id)),
            Err(error) => {
                let mut tasks = lock(&self.tasks);
                if let Some(entry) = tasks.get_mut(&current_id) {
                    let matches = matches!(
                        &entry.wait,
                        Some(TaskWait::Host { wait_id: stored, .. }) if *stored == wait_id
                    );
                    if matches {
                        entry.wait = None;
                        entry.state = TaskRunState::Running;
                        entry.cell.set_status(TaskStatus::Running);
                    }
                }
                Err(error)
            }
        }
    }

    /// Starts one `freya.jobs.wait(job_id)` operation.
    ///
    /// The current task suspends on a host continuation and the dispatcher
    /// waits for the job terminal outcome bound to the task's Rust-owned
    /// [`CallContext`]. A dispatcher error fails the wait immediately and
    /// restores the task to `Running` without leaving a wait behind.
    pub(crate) fn start_job_wait(
        &self,
        dispatcher: &Arc<dyn HostDispatcher>,
        job_id: u64,
    ) -> Result<AwaitStart, LuaHostError> {
        let current_id = self.current_task().ok_or_else(async_outside_task)?;
        let wait_id = self.allocate_wait();
        let continuation = HostContinuation::new(current_id, wait_id, Arc::clone(&self.wake));
        let context = {
            let mut tasks = lock(&self.tasks);
            let Some(entry) = tasks.get_mut(&current_id) else {
                return Err(async_outside_task());
            };
            if entry.cell.is_cancel_requested() {
                return Err(task_cancelled());
            }
            entry.wait = Some(TaskWait::Host {
                wait_id,
                continuation: continuation.clone(),
            });
            entry.state = TaskRunState::Waiting;
            entry.cell.set_status(TaskStatus::Waiting);
            entry.context.clone()
        };
        match dispatcher.wait_job(job_id, continuation, &context) {
            Ok(()) => Ok(AwaitStart::Pending(wait_id)),
            Err(error) => {
                let mut tasks = lock(&self.tasks);
                if let Some(entry) = tasks.get_mut(&current_id) {
                    let matches = matches!(
                        &entry.wait,
                        Some(TaskWait::Host { wait_id: stored, .. }) if *stored == wait_id
                    );
                    if matches {
                        entry.wait = None;
                        entry.state = TaskRunState::Running;
                        entry.cell.set_status(TaskStatus::Running);
                    }
                }
                Err(error)
            }
        }
    }

    /// Starts one `freya.events.emit(name, payload, options)` operation.
    ///
    /// The current task suspends on a host continuation and the dispatcher
    /// emits the scoped live event bound to the task's Rust-owned
    /// [`CallContext`]. A dispatcher error fails the emission immediately and
    /// restores the task to `Running` without leaving a wait behind.
    pub(crate) fn start_event_emit(
        &self,
        dispatcher: &Arc<dyn HostDispatcher>,
        request: HostEventEmission,
    ) -> Result<AwaitStart, LuaHostError> {
        let current_id = self.current_task().ok_or_else(async_outside_task)?;
        let wait_id = self.allocate_wait();
        let continuation = HostContinuation::new(current_id, wait_id, Arc::clone(&self.wake));
        let context = {
            let mut tasks = lock(&self.tasks);
            let Some(entry) = tasks.get_mut(&current_id) else {
                return Err(async_outside_task());
            };
            if entry.cell.is_cancel_requested() {
                return Err(task_cancelled());
            }
            entry.wait = Some(TaskWait::Host {
                wait_id,
                continuation: continuation.clone(),
            });
            entry.state = TaskRunState::Waiting;
            entry.cell.set_status(TaskStatus::Waiting);
            entry.context.clone()
        };
        match dispatcher.emit_event(request, continuation, &context) {
            Ok(()) => Ok(AwaitStart::Pending(wait_id)),
            Err(error) => {
                let mut tasks = lock(&self.tasks);
                if let Some(entry) = tasks.get_mut(&current_id) {
                    let matches = matches!(
                        &entry.wait,
                        Some(TaskWait::Host { wait_id: stored, .. }) if *stored == wait_id
                    );
                    if matches {
                        entry.wait = None;
                        entry.state = TaskRunState::Running;
                        entry.cell.set_status(TaskStatus::Running);
                    }
                }
                Err(error)
            }
        }
    }

    /// Starts one `task:join()` operation.
    pub(crate) fn start_join(
        &self,
        _lua: &Lua,
        target: &Arc<TaskCell>,
    ) -> Result<AwaitStart, LuaHostError> {
        let current_id = self.current_task().ok_or_else(async_outside_task)?;
        if target.id == current_id {
            return Err(LuaHostError::new(
                LuaHostErrorCode::AsyncState,
                "a task cannot join itself",
            ));
        }
        let wait_id = self.allocate_wait();
        let outcome = {
            let mut tasks = lock(&self.tasks);
            let Some(entry) = tasks.get_mut(&current_id) else {
                return Err(async_outside_task());
            };
            if entry.cell.is_cancel_requested() {
                return Err(task_cancelled());
            }
            let mut target_state = lock(&target.state);
            if let Some(outcome) = target_state.outcome.clone() {
                Some(outcome)
            } else {
                target_state.joiners.push(current_id);
                entry.wait = Some(TaskWait::Join {
                    wait_id,
                    target: Arc::clone(target),
                });
                entry.state = TaskRunState::Waiting;
                entry.cell.set_status(TaskStatus::Waiting);
                None
            }
        };
        match outcome {
            Some(outcome) => outcome_to_start(outcome),
            None => Ok(AwaitStart::Pending(wait_id)),
        }
    }

    /// Suspends the current task waiting for the next stream item.
    pub(crate) fn start_stream_next_wait(
        &self,
        stream: Arc<StreamCell>,
    ) -> Result<(TaskId, WaitId), LuaHostError> {
        let current_id = self.current_task().ok_or_else(async_outside_task)?;
        let wait_id = self.allocate_wait();
        let mut tasks = lock(&self.tasks);
        let Some(entry) = tasks.get_mut(&current_id) else {
            return Err(async_outside_task());
        };
        if entry.cell.is_cancel_requested() {
            return Err(task_cancelled());
        }
        entry.wait = Some(TaskWait::StreamNext { wait_id, stream });
        entry.state = TaskRunState::Waiting;
        entry.cell.set_status(TaskStatus::Waiting);
        Ok((current_id, wait_id))
    }

    /// Suspends the current task waiting for stream capacity.
    pub(crate) fn start_stream_push_wait(
        &self,
        stream: Arc<StreamCell>,
    ) -> Result<(TaskId, WaitId), LuaHostError> {
        let current_id = self.current_task().ok_or_else(async_outside_task)?;
        let wait_id = self.allocate_wait();
        let mut tasks = lock(&self.tasks);
        let Some(entry) = tasks.get_mut(&current_id) else {
            return Err(async_outside_task());
        };
        if entry.cell.is_cancel_requested() {
            return Err(task_cancelled());
        }
        entry.wait = Some(TaskWait::StreamPush { wait_id, stream });
        entry.state = TaskRunState::Waiting;
        entry.cell.set_status(TaskStatus::Waiting);
        Ok((current_id, wait_id))
    }

    /// Delivers the next item (or end-of-stream) to a suspended consumer.
    pub(crate) fn wake_stream_next(
        &self,
        task_id: TaskId,
        wait_id: WaitId,
        item: Option<HostValue>,
    ) -> bool {
        self.wake_waiting(task_id, wait_id, ResumePayload::StreamNext(item), |wait| {
            matches!(wait, TaskWait::StreamNext { .. })
        })
    }

    /// Delivers the outcome of a suspended stream push.
    pub(crate) fn wake_stream_push(
        &self,
        task_id: TaskId,
        wait_id: WaitId,
        result: Result<(), LuaHostError>,
    ) -> bool {
        self.wake_waiting(
            task_id,
            wait_id,
            ResumePayload::StreamPush(result),
            |wait| matches!(wait, TaskWait::StreamPush { .. }),
        )
    }

    fn wake_waiting(
        &self,
        task_id: TaskId,
        wait_id: WaitId,
        payload: ResumePayload,
        matches_wait: impl FnOnce(&TaskWait) -> bool,
    ) -> bool {
        let mut tasks = lock(&self.tasks);
        let Some(entry) = tasks.get_mut(&task_id) else {
            return false;
        };
        if !matches!(entry.state, TaskRunState::Waiting) {
            return false;
        }
        let matches = match &entry.wait {
            Some(wait) => wait.wait_id() == wait_id && matches_wait(wait),
            None => false,
        };
        if !matches {
            return false;
        }
        entry.wait = None;
        entry.state = TaskRunState::Ready(payload);
        self.schedule(entry, task_id);
        true
    }

    /// Converts host continuation wake events into ready task resumptions.
    pub(crate) fn process_wake_events(&self) {
        for (task_id, wait_id) in self.wake.take_events() {
            let mut tasks = lock(&self.tasks);
            let Some(entry) = tasks.get_mut(&task_id) else {
                continue;
            };
            if !matches!(entry.state, TaskRunState::Waiting) {
                continue;
            }
            let outcome = match &entry.wait {
                Some(TaskWait::Host {
                    wait_id: stored,
                    continuation,
                }) if *stored == wait_id => continuation.outcome(),
                _ => None,
            };
            let Some(outcome) = outcome else {
                continue;
            };
            entry.wait = None;
            entry.state = TaskRunState::Ready(ResumePayload::Host(outcome));
            self.schedule(entry, task_id);
        }
    }

    /// Pops the next scheduled task identity.
    pub(crate) fn next_ready(&self) -> Option<TaskId> {
        lock(&self.ready).pop_front()
    }

    /// Resumes and drives one task step on the realm owner thread.
    pub(crate) fn run_ready_task(
        &self,
        lua: &Lua,
        state: &Arc<SdkState>,
        meter: &InstructionMeter,
        task_id: TaskId,
    ) -> Result<(), LuaHostError> {
        let plan = {
            let mut tasks = lock(&self.tasks);
            let Some(entry) = tasks.get_mut(&task_id) else {
                return Ok(());
            };
            entry.scheduled = false;
            let context = entry.context.clone();
            let thread = entry.thread.clone();
            match std::mem::replace(&mut entry.state, TaskRunState::Running) {
                TaskRunState::Pending => {
                    let args = entry.initial_args.take();
                    entry.cell.set_status(TaskStatus::Running);
                    StepPlan::Start {
                        thread,
                        args,
                        context,
                    }
                }
                TaskRunState::Ready(payload) => {
                    entry.cell.set_status(TaskStatus::Running);
                    StepPlan::Resume {
                        thread,
                        payload,
                        context,
                    }
                }
                TaskRunState::Waiting => {
                    entry.state = TaskRunState::Waiting;
                    StepPlan::Skip
                }
                TaskRunState::Running => StepPlan::Skip,
            }
        };

        let (thread, context, args) = match plan {
            StepPlan::Skip => return Ok(()),
            StepPlan::Start {
                thread,
                args,
                context,
            } => {
                let built = match build_initial_args(args) {
                    Ok(args) => args,
                    Err(error) => {
                        self.finish_task(
                            task_id,
                            TaskOutcome::Failed(LuaHostError::new(
                                LuaHostErrorCode::Internal,
                                format!("building task arguments failed: {error}"),
                            )),
                        );
                        return Ok(());
                    }
                };
                (thread, context, built)
            }
            StepPlan::Resume {
                thread,
                payload,
                context,
            } => {
                let built = match build_resume_args(lua, payload) {
                    Ok(args) => args,
                    Err(error) => {
                        let classified =
                            classify_mlua_error(error, LuaHostErrorCode::CallbackFailed);
                        let fatal = is_fatal_code(classified.code());
                        self.finish_task(task_id, TaskOutcome::Failed(classified.clone()));
                        if fatal {
                            return Err(classified);
                        }
                        return Ok(());
                    }
                };
                (thread, context, built)
            }
        };

        *lock(&self.current) = Some(task_id);
        *lock(&state.current) = Some(context);
        let result = thread.resume::<MultiValue>(args);
        let finished = thread.is_finished();
        lock(&self.current).take();
        lock(&state.current).take();

        match result {
            Err(error) => {
                let classified = if meter.exceeded() {
                    instruction_limit_error()
                } else {
                    classify_mlua_error(error, LuaHostErrorCode::CallbackFailed)
                };
                let fatal = is_fatal_code(classified.code());
                if fatal {
                    self.finish_task(task_id, TaskOutcome::Failed(classified.clone()));
                    return Err(classified);
                }
                let outcome = if self.cancel_requested(task_id) {
                    TaskOutcome::Cancelled
                } else {
                    TaskOutcome::Failed(classified)
                };
                self.finish_task(task_id, outcome);
                Ok(())
            }
            Ok(values) => {
                if meter.exceeded() {
                    let error = instruction_limit_error();
                    self.finish_task(task_id, TaskOutcome::Failed(error.clone()));
                    return Err(error);
                }
                if finished {
                    if self.cancel_requested(task_id) {
                        self.finish_task(task_id, TaskOutcome::Cancelled);
                        return Ok(());
                    }
                    match values_to_table(lua, values) {
                        Ok((results, count)) => {
                            self.finish_task(task_id, TaskOutcome::Returned { results, count });
                            Ok(())
                        }
                        Err(error) => {
                            let fatal = is_fatal_code(error.code());
                            self.finish_task(task_id, TaskOutcome::Failed(error.clone()));
                            if fatal {
                                Err(error)
                            } else {
                                Ok(())
                            }
                        }
                    }
                } else {
                    let wait_id = match validate_yield(&values) {
                        Some(wait_id) => wait_id,
                        None => {
                            let outcome = if self.cancel_requested(task_id) {
                                TaskOutcome::Cancelled
                            } else {
                                TaskOutcome::Failed(LuaHostError::new(
                                    LuaHostErrorCode::AsyncState,
                                    "a freya.async task yielded outside a tracked await",
                                ))
                            };
                            self.finish_task(task_id, outcome);
                            return Ok(());
                        }
                    };
                    if !self.matches_wait(task_id, wait_id) {
                        let outcome = if self.cancel_requested(task_id) {
                            TaskOutcome::Cancelled
                        } else {
                            TaskOutcome::Failed(LuaHostError::new(
                                LuaHostErrorCode::AsyncState,
                                "a freya.async task yielded for an unknown wait",
                            ))
                        };
                        self.finish_task(task_id, outcome);
                        return Ok(());
                    }
                    Ok(())
                }
            }
        }
    }

    fn cancel_requested(&self, task_id: TaskId) -> bool {
        let tasks = lock(&self.tasks);
        tasks
            .get(&task_id)
            .map(|entry| entry.cell.is_cancel_requested())
            .unwrap_or(false)
    }

    fn matches_wait(&self, task_id: TaskId, wait_id: WaitId) -> bool {
        let tasks = lock(&self.tasks);
        let Some(entry) = tasks.get(&task_id) else {
            return false;
        };
        matches!(entry.state, TaskRunState::Waiting)
            && entry
                .wait
                .as_ref()
                .map(|wait| wait.wait_id() == wait_id)
                .unwrap_or(false)
    }

    fn finish_task(&self, task_id: TaskId, outcome: TaskOutcome) {
        let mut tasks = lock(&self.tasks);
        let Some(entry) = tasks.remove(&task_id) else {
            return;
        };
        let cell = Arc::clone(&entry.cell);
        let joiners = {
            let mut cell_state = lock(&cell.state);
            cell_state.status = match &outcome {
                TaskOutcome::Returned { .. } => TaskStatus::Finished,
                TaskOutcome::Failed(_) => TaskStatus::Failed,
                TaskOutcome::Cancelled => TaskStatus::Cancelled,
            };
            cell_state.outcome = Some(outcome);
            std::mem::take(&mut cell_state.joiners)
        };
        for joiner in joiners {
            let Some(joiner_entry) = tasks.get_mut(&joiner) else {
                continue;
            };
            let matches = matches!(
                &joiner_entry.wait,
                Some(TaskWait::Join { target, .. }) if Arc::ptr_eq(target, &cell)
            );
            if matches && matches!(joiner_entry.state, TaskRunState::Waiting) {
                joiner_entry.wait = None;
                joiner_entry.state = TaskRunState::Ready(ResumePayload::Join {
                    target: Arc::clone(&cell),
                });
                self.schedule(joiner_entry, joiner);
            }
        }
    }

    /// Cancels every task created at or after `mark` after a failed load.
    pub(crate) fn rollback_from(&self, mark: TaskId) {
        let mut contexts = Vec::new();
        {
            let mut tasks = lock(&self.tasks);
            let ids = tasks
                .keys()
                .copied()
                .filter(|id| *id >= mark)
                .collect::<Vec<_>>();
            for id in ids {
                if let Some(entry) = tasks.remove(&id) {
                    if let Some(TaskWait::Host { continuation, .. }) = &entry.wait {
                        continuation.close_for_shutdown();
                    }
                    contexts.push(entry.context);
                    let mut cell_state = lock(&entry.cell.state);
                    if cell_state.outcome.is_none() {
                        cell_state.status = TaskStatus::Cancelled;
                        cell_state.outcome = Some(TaskOutcome::Cancelled);
                    }
                }
            }
            let mut ready = lock(&self.ready);
            ready.retain(|id| *id < mark);
        }
        for context in contexts {
            context.cancellation().cancel();
        }
    }

    /// Cancels every pending continuation and drops all task state.
    pub(crate) fn shutdown(&self) {
        let mut contexts = Vec::new();
        {
            let mut tasks = lock(&self.tasks);
            for entry in tasks.values() {
                if let Some(TaskWait::Host { continuation, .. }) = &entry.wait {
                    continuation.close_for_shutdown();
                }
                contexts.push(entry.context.clone());
            }
            tasks.clear();
            lock(&self.ready).clear();
            lock(&self.current).take();
            self.wake.clear();
        }
        for context in contexts {
            context.cancellation().cancel();
        }
    }
}

enum StepPlan {
    Skip,
    Start {
        thread: Thread,
        args: Option<(Table, usize)>,
        context: CallContext,
    },
    Resume {
        thread: Thread,
        payload: ResumePayload,
        context: CallContext,
    },
}

fn build_initial_args(args: Option<(Table, usize)>) -> mlua::Result<MultiValue> {
    let mut values = MultiValue::new();
    if let Some((table, count)) = args {
        for index in 1..=count {
            values.push_back(table.get::<Value>(index)?);
        }
    }
    Ok(values)
}

fn build_resume_args(lua: &Lua, payload: ResumePayload) -> mlua::Result<MultiValue> {
    match payload {
        ResumePayload::Host(ContinuationOutcome::Value(value)) => host_value_success(lua, &value),
        ResumePayload::Host(ContinuationOutcome::Error(error))
        | ResumePayload::Cancelled(error) => failure_args(lua, &error),
        ResumePayload::Join { target } => match target.outcome() {
            Some(TaskOutcome::Returned { results, count }) => {
                let mut values = MultiValue::new();
                values.push_back(Value::Boolean(true));
                for index in 1..=count {
                    values.push_back(results.get::<Value>(index)?);
                }
                Ok(values)
            }
            Some(TaskOutcome::Failed(error)) => failure_args(lua, &error),
            Some(TaskOutcome::Cancelled) | None => failure_args(lua, &task_cancelled()),
        },
        ResumePayload::StreamNext(Some(item)) => host_value_success(lua, &item),
        ResumePayload::StreamNext(None) => {
            let mut values = MultiValue::new();
            values.push_back(Value::Boolean(true));
            values.push_back(Value::Nil);
            Ok(values)
        }
        ResumePayload::StreamPush(Ok(())) => {
            let mut values = MultiValue::new();
            values.push_back(Value::Boolean(true));
            values.push_back(Value::Boolean(true));
            Ok(values)
        }
        ResumePayload::StreamPush(Err(error)) => failure_args(lua, &error),
    }
}

fn host_value_success(lua: &Lua, value: &HostValue) -> mlua::Result<MultiValue> {
    let mut values = MultiValue::new();
    values.push_back(Value::Boolean(true));
    match to_lua(lua, value) {
        Ok(converted) => values.push_back(converted),
        Err(error) => return failure_args(lua, &error),
    }
    Ok(values)
}

fn failure_args(lua: &Lua, error: &LuaHostError) -> mlua::Result<MultiValue> {
    let failure = lua.create_userdata(AsyncFailure(error.clone()))?;
    let mut values = MultiValue::new();
    values.push_back(Value::Boolean(false));
    values.push_back(Value::UserData(failure));
    Ok(values)
}

fn outcome_to_start(outcome: TaskOutcome) -> Result<AwaitStart, LuaHostError> {
    match outcome {
        TaskOutcome::Returned { results, count } => {
            let mut values = MultiValue::new();
            for index in 1..=count {
                let value = results.get::<Value>(index).map_err(|error| {
                    LuaHostError::new(
                        LuaHostErrorCode::Internal,
                        format!("reading a task result failed: {error}"),
                    )
                })?;
                values.push_back(value);
            }
            Ok(AwaitStart::Ready(values))
        }
        TaskOutcome::Failed(error) => Err(error),
        TaskOutcome::Cancelled => Err(task_cancelled()),
    }
}

fn values_to_table(lua: &Lua, values: MultiValue) -> Result<(Table, usize), LuaHostError> {
    let count = values.len();
    let table = lua
        .create_table()
        .map_err(|error| classify_mlua_error(error, LuaHostErrorCode::CallbackFailed))?;
    for (index, value) in values.into_iter().enumerate() {
        table
            .set(index + 1, value)
            .map_err(|error| classify_mlua_error(error, LuaHostErrorCode::CallbackFailed))?;
    }
    Ok((table, count))
}

fn validate_yield(values: &MultiValue) -> Option<WaitId> {
    if values.len() != 2 {
        return None;
    }
    let marker = values.front()?;
    let wait = values.get(1)?;
    match (marker, wait) {
        (Value::UserData(userdata), Value::Integer(wait_id)) if userdata.is::<AsyncMarker>() => {
            u64::try_from(*wait_id).ok().filter(|wait_id| *wait_id > 0)
        }
        _ => None,
    }
}

fn async_outside_task() -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::AsyncState,
        "this operation requires a freya.async task",
    )
}

fn task_cancelled() -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::Cancelled, "the task was cancelled")
}

fn is_fatal_code(code: LuaHostErrorCode) -> bool {
    matches!(
        code,
        LuaHostErrorCode::InstructionLimit | LuaHostErrorCode::MemoryLimit
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
