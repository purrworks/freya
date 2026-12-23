//! Realm ownership, bounded command scheduling and Lua execution.
//!
//! One [`RealmHandle`] owns exactly one Lua 5.4 state through one dedicated
//! thread. The thread is the only place the state is touched. Other threads
//! submit bounded commands and wait on a completion notification; they never
//! hold a Lua value, poll a flag or re-enter the realm.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::thread::{JoinHandle, ThreadId};

use mlua::{Function, HookTriggers, Lua, LuaOptions, RegistryKey, Value, VmState};

use crate::bridge::{CallContext, HostDispatcher};
use crate::continuation::{AsyncWake, AsyncWakeSignal};
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::package::PackageSource;
use crate::registration::{CallbackId, LuaRegistrations};
use crate::sdk;
use crate::stream::StreamRuntime;
use crate::task::TaskRuntime;
use crate::trust::RealmTrustMode;
use crate::value::{from_lua, to_lua, validate_host_value, HostValue, ValueLimits};

/// The resource budget of one realm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RealmLimits {
    /// Maximum Lua heap bytes.
    pub max_memory_bytes: usize,
    /// Maximum executed Lua instructions per realm turn.
    ///
    /// A turn is one realm command or one host continuation wake and every
    /// task coroutine resumed while draining that turn. Concurrent coroutines
    /// share the same budget, and a runaway coroutine terminates the realm
    /// instead of wedging the owner thread.
    pub max_instructions: u64,
    /// How often the instruction hook runs.
    pub instruction_check_interval: u32,
    /// Capacity of the inbound command queue.
    pub queue_capacity: usize,
    /// Maximum live `freya.async` tasks in the realm.
    pub max_tasks: usize,
    /// Maximum open `freya.async` streams in the realm.
    pub max_streams: usize,
    /// Maximum buffered items in one `freya.async` stream.
    pub max_stream_items: usize,
    /// Maximum byte length of one package-local Lua module source.
    ///
    /// Applies to module text loaded through the App Managed host-controlled
    /// `require`; the entry chunk follows the package entry loading policy.
    pub max_module_bytes: usize,
    /// Limits used when a Lua value crosses into Rust.
    pub value_limits: ValueLimits,
}

impl RealmLimits {
    /// Rejects a budget that could not be enforced.
    pub fn validate(&self) -> Result<(), LuaHostError> {
        if self.max_memory_bytes == 0
            || self.max_instructions == 0
            || self.instruction_check_interval == 0
            || self.queue_capacity == 0
            || self.max_tasks == 0
            || self.max_streams == 0
            || self.max_stream_items == 0
            || self.max_module_bytes == 0
        {
            return Err(LuaHostError::new(
                LuaHostErrorCode::InvalidConfig,
                "realm memory, instruction, hook, queue, task, stream and module limits must be greater than zero",
            ));
        }
        self.value_limits.validate()
    }
}

impl Default for RealmLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: 16 * 1024 * 1024,
            max_instructions: 10_000_000,
            instruction_check_interval: 1000,
            queue_capacity: 64,
            max_tasks: 32,
            max_streams: 32,
            max_stream_items: 64,
            max_module_bytes: 256 * 1024,
            value_limits: ValueLimits::default(),
        }
    }
}

/// The future returned by a realm command.
///
/// It completes when the realm thread has produced a response. Dropping it
/// only drops the response slot; it never cancels work that is already running
/// in the realm.
pub struct RealmFuture<T> {
    slot: Arc<ResponseSlot<T>>,
}

impl<T> RealmFuture<T> {
    fn new(slot: Arc<ResponseSlot<T>>) -> Self {
        Self { slot }
    }

    /// Creates a future that is already complete with `value`.
    pub fn ready(value: T) -> Self {
        let slot = Arc::new(ResponseSlot::new());
        slot.complete(value);
        Self { slot }
    }
}

impl<T> Future for RealmFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        let this = self.get_mut();
        this.slot.poll(context)
    }
}

impl<T> std::fmt::Debug for RealmFuture<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RealmFuture")
    }
}

struct ResponseSlot<T> {
    state: Mutex<ResponseState<T>>,
}

struct ResponseState<T> {
    value: Option<T>,
    waker: Option<Waker>,
}

impl<T> ResponseSlot<T> {
    fn new() -> Self {
        Self {
            state: Mutex::new(ResponseState {
                value: None,
                waker: None,
            }),
        }
    }

    fn complete(&self, value: T) {
        let mut state = lock(&self.state);
        state.value = Some(value);
        let waker = state.waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn poll(&self, context: &mut Context<'_>) -> Poll<T> {
        let mut state = lock(&self.state);
        if let Some(value) = state.value.take() {
            state.waker = None;
            return Poll::Ready(value);
        }
        state.waker = Some(context.waker().clone());
        if let Some(value) = state.value.take() {
            state.waker = None;
            return Poll::Ready(value);
        }
        Poll::Pending
    }
}

/// One realm's public handle.
///
/// The handle is cloneable and may be held after the realm closed; every new
/// invocation then fails with [`LuaHostErrorCode::RealmClosed`].
#[derive(Clone)]
pub struct RealmHandle {
    shared: Arc<RealmShared>,
    commands: Arc<RealmCommandSender>,
    trust_mode: RealmTrustMode,
    value_limits: ValueLimits,
}

impl RealmHandle {
    /// Starts one Lua 5.4 realm with the selected trust mode on its own
    /// thread.
    pub(crate) fn start(
        limits: RealmLimits,
        dispatcher: Arc<dyn HostDispatcher>,
        trust_mode: RealmTrustMode,
    ) -> Result<Self, LuaHostError> {
        limits.validate()?;
        trust_mode.ensure_enforceable()?;
        let commands = Arc::new(RealmQueue::new(limits.queue_capacity));
        let thread_commands = Arc::clone(&commands);
        let (ready_sender, ready_receiver) = sync_channel(1);
        let shared = Arc::new(RealmShared {
            closed: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            owner_thread: Mutex::new(None),
            thread: Mutex::new(None),
        });
        let thread_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("freya-lua-realm".to_owned())
            .spawn(move || {
                realm_thread(
                    limits,
                    dispatcher,
                    thread_shared,
                    thread_commands,
                    trust_mode,
                    ready_sender,
                )
            })
            .map_err(|error| {
                LuaHostError::new(
                    LuaHostErrorCode::Internal,
                    format!("spawning the Lua realm thread failed: {error}"),
                )
            })?;
        {
            let mut slot = lock(&shared.thread);
            *slot = Some(handle);
        }

        let ready = ready_receiver.recv().map_err(|_| {
            LuaHostError::new(
                LuaHostErrorCode::Internal,
                "the Lua realm thread stopped before it reported readiness",
            )
        })?;
        match ready {
            Ok(()) => Ok(Self {
                shared,
                commands: Arc::new(RealmCommandSender { queue: commands }),
                trust_mode,
                value_limits: limits.value_limits,
            }),
            Err(error) => {
                shared.closed.store(true, Ordering::Release);
                shared.failed.store(true, Ordering::Release);
                join_thread(&shared);
                Err(error)
            }
        }
    }

    /// Returns the fixed trust mode this realm started with.
    pub fn trust_mode(&self) -> RealmTrustMode {
        self.trust_mode
    }

    /// Returns whether the realm has stopped accepting new invocations.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Returns whether the realm terminated because a resource limit was hit.
    pub fn is_failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }

    /// Returns whether the current thread is this realm's owner thread.
    ///
    /// A host callback running on the owner thread must not enqueue work back
    /// into the same realm: the owner would wait on itself. Callers use this
    /// check to reject a reentrant call with a structured error instead.
    pub fn is_owner_thread(&self) -> bool {
        lock(&self.shared.owner_thread)
            .map(|owner| owner == std::thread::current().id())
            .unwrap_or(false)
    }

    /// Evaluates a chunk and returns its converted result.
    pub fn eval(
        &self,
        source: impl Into<String>,
        chunk_name: impl Into<String>,
        context: CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        let response = Arc::new(ResponseSlot::new());
        let command = RealmCommand::Eval(EvalCommand {
            source: source.into(),
            chunk_name: chunk_name.into(),
            context,
            response: Arc::clone(&response),
        });
        match self.try_send(command) {
            Ok(()) => RealmFuture::new(response),
            Err(error) => {
                response.complete(Err(error));
                RealmFuture::new(response)
            }
        }
    }

    /// Stops accepting new invocations and asks the realm thread to exit.
    ///
    /// Closing marks the queue closed without waiting for a free slot, so it
    /// never blocks even when the queue is full. A call that was already
    /// accepted before the close may still run before the thread exits. This
    /// does not interrupt an invocation already running on the owner thread;
    /// use [`Self::shutdown`] to wait for it.
    pub fn close(&self) {
        if self.shared.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Marking the handle closed first is what makes new calls fail
        // immediately; closing the queue only lets the thread release its Lua
        // state after the work it already accepted.
        self.commands.close();
    }

    /// Closes the realm and waits for its thread to release the Lua state.
    ///
    /// The close itself never waits for queue capacity, but the join waits for
    /// a command already executing on the owner thread. A host operation that
    /// ignores its cancellation signal is not interrupted.
    ///
    /// A caller must not invoke this from inside the realm's own thread.
    pub fn shutdown(&self) {
        self.close();
        join_thread(&self.shared);
    }

    /// Loads one entry source and returns the raw callbacks it registered.
    ///
    /// Registrations are recorded while the entry chunk executes and are
    /// returned to the caller as data. Interpreting them as kernel services,
    /// events, commands or purr-kit tools belongs to the runtime layer.
    ///
    /// For an App Managed realm, the entry's [`PackageSource`] module root is
    /// resolved and its package-local module cache is reset before the entry
    /// runs. A failed entry load or realm teardown clears that cache. Host
    /// Trusted realms keep their ambient `package`/`require` behaviour and do
    /// not use the package-local module root.
    pub fn load(
        &self,
        source: &PackageSource,
        context: CallContext,
    ) -> RealmFuture<Result<LuaRegistrations, LuaHostError>> {
        let (code, chunk_name) = match source.read() {
            Ok(source) => source,
            Err(error) => {
                let response = Arc::new(ResponseSlot::new());
                response.complete(Err(error));
                return RealmFuture::new(response);
            }
        };
        let module_root = if self.trust_mode == RealmTrustMode::AppManaged {
            match source.resolve_module_root() {
                Ok(root) => root,
                Err(error) => {
                    let response = Arc::new(ResponseSlot::new());
                    response.complete(Err(error));
                    return RealmFuture::new(response);
                }
            }
        } else {
            None
        };
        let response = Arc::new(ResponseSlot::new());
        let command = RealmCommand::Load(LoadCommand {
            source: code,
            chunk_name,
            module_root,
            context,
            response: Arc::clone(&response),
        });
        match self.try_send(command) {
            Ok(()) => RealmFuture::new(response),
            Err(error) => {
                response.complete(Err(error));
                RealmFuture::new(response)
            }
        }
    }

    /// Invokes one callback previously returned by [`RealmHandle::load`].
    pub fn call_callback(
        &self,
        callback: CallbackId,
        arguments: HostValue,
        context: CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        self.enqueue_call(CallKind::Callback, callback, arguments, context)
    }

    /// Invokes one UI view callback previously returned by [`RealmHandle::load`].
    ///
    /// The callback runs on the realm owner thread and may return only bounded
    /// [`HostValue`] data. A missing callback reports
    /// [`LuaHostErrorCode::UiViewNotFound`]; a Lua error or an invalid return
    /// value such as a function, userdata or cyclic table reports
    /// [`LuaHostErrorCode::UiViewFailed`] without stopping the realm. A
    /// cancelled context reports [`LuaHostErrorCode::Cancelled`], and realm
    /// closure, realm failure, resource limits and queue exhaustion keep their
    /// own structured codes.
    pub fn render_view(
        &self,
        callback: CallbackId,
        arguments: HostValue,
        context: CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        if context.is_cancelled() {
            return RealmFuture::ready(Err(LuaHostError::new(
                LuaHostErrorCode::Cancelled,
                "the UI view callback was cancelled before it started",
            )));
        }
        self.enqueue_call(CallKind::UiView, callback, arguments, context)
    }

    /// Invokes one UI action callback previously returned by [`RealmHandle::load`].
    ///
    /// The callback runs on the realm owner thread and may return only bounded
    /// [`HostValue`] data. A missing callback reports
    /// [`LuaHostErrorCode::UiActionNotFound`]; a Lua error or an invalid return
    /// value such as a function, userdata or cyclic table reports
    /// [`LuaHostErrorCode::UiActionFailed`] without stopping the realm. An
    /// argument payload outside the realm [`ValueLimits`] fails with
    /// [`LuaHostErrorCode::ValueLimitExceeded`] or
    /// [`LuaHostErrorCode::ValueInvalid`] before any Lua code runs. A
    /// cancelled context reports [`LuaHostErrorCode::Cancelled`], and realm
    /// closure, realm failure, resource limits and queue exhaustion keep their
    /// own structured codes.
    pub fn invoke_ui_action(
        &self,
        callback: CallbackId,
        arguments: HostValue,
        context: CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        if context.is_cancelled() {
            return RealmFuture::ready(Err(LuaHostError::new(
                LuaHostErrorCode::Cancelled,
                "the UI action callback was cancelled before it started",
            )));
        }
        if let Err(error) = validate_host_value(&arguments, &self.value_limits) {
            return RealmFuture::ready(Err(error));
        }
        self.enqueue_call(CallKind::UiAction, callback, arguments, context)
    }

    /// Releases a callback registered in the realm registry.
    ///
    /// The entry is removed on the realm owner thread so its registry value is
    /// dropped and a later invocation of the same id reports the missing
    /// callback code. Releasing an unknown or already released id is a no-op.
    /// The release is queued behind already accepted commands and never waits
    /// for the owner thread; a closed realm reports `REALM_CLOSED` and a full
    /// command queue reports `QUEUE_FULL`.
    ///
    /// # Errors
    ///
    /// The realm is closed or failed, or the bounded command queue is full.
    pub fn release_callback(&self, callback: CallbackId) -> Result<(), LuaHostError> {
        self.try_send(RealmCommand::ReleaseCallback(callback))
    }

    fn enqueue_call(
        &self,
        kind: CallKind,
        callback: CallbackId,
        arguments: HostValue,
        context: CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        let response = Arc::new(ResponseSlot::new());
        let command = RealmCommand::Call(CallCommand {
            kind,
            callback,
            arguments,
            context,
            response: Arc::clone(&response),
        });
        match self.try_send(command) {
            Ok(()) => RealmFuture::new(response),
            Err(error) => {
                response.complete(Err(error));
                RealmFuture::new(response)
            }
        }
    }

    fn try_send(&self, command: RealmCommand) -> Result<(), LuaHostError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the Lua realm is closed",
            ));
        }
        if self.shared.failed.load(Ordering::Acquire) {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmFailed,
                "the Lua realm terminated after a resource limit",
            ));
        }
        match self.commands.try_send(command) {
            Ok(()) => Ok(()),
            Err(RealmQueueSendError::Full) => Err(LuaHostError::new(
                LuaHostErrorCode::QueueFull,
                "the Lua realm command queue is full",
            )),
            Err(RealmQueueSendError::Closed) => Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the Lua realm thread has stopped",
            )),
        }
    }
}

struct RealmShared {
    closed: AtomicBool,
    failed: AtomicBool,
    owner_thread: Mutex<Option<std::thread::ThreadId>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

fn join_thread(shared: &Arc<RealmShared>) {
    let handle = lock(&shared.thread).take();
    if let Some(handle) = handle {
        let _joined = handle.join();
    }
}

enum RealmCommand {
    Load(LoadCommand),
    Eval(EvalCommand),
    Call(CallCommand),
    ReleaseCallback(CallbackId),
    AsyncWake,
}

/// The owner thread's bounded command queue.
///
/// The capacity bounds accepted commands only. Closing flips
/// `RealmQueueState::closed` and wakes the owner without taking a slot, so a
/// full queue can never make a close block.
struct RealmQueue {
    state: Mutex<RealmQueueState>,
    ready: Condvar,
}

struct RealmQueueState {
    commands: VecDeque<RealmCommand>,
    capacity: usize,
    closed: bool,
    wake_pending: bool,
}

enum RealmQueueSendError {
    Full,
    Closed,
}

impl RealmQueue {
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(RealmQueueState {
                commands: VecDeque::new(),
                capacity,
                closed: false,
                wake_pending: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn try_send(&self, command: RealmCommand) -> Result<(), RealmQueueSendError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(RealmQueueSendError::Closed);
        }
        if state.commands.len() >= state.capacity {
            return Err(RealmQueueSendError::Full);
        }
        state.commands.push_back(command);
        self.ready.notify_one();
        Ok(())
    }

    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        self.ready.notify_all();
    }

    /// Records one wake that could not be enqueued because the bounded
    /// command queue was full. The pending wake is delivered by the owner
    /// loop as soon as it drains a slot, without taking queue capacity.
    fn notify_wake(&self) {
        let mut state = lock(&self.state);
        state.wake_pending = true;
        self.ready.notify_one();
    }

    fn recv(&self) -> Option<RealmCommand> {
        let mut state = lock(&self.state);
        loop {
            if let Some(command) = state.commands.pop_front() {
                return Some(command);
            }
            if state.closed {
                return None;
            }
            if state.wake_pending {
                state.wake_pending = false;
                return Some(RealmCommand::AsyncWake);
            }
            state = match self.ready.wait(state) {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }

    fn try_recv(&self) -> Option<RealmCommand> {
        lock(&self.state).commands.pop_front()
    }
}

/// Keeps the queue closed after the last handle is dropped.
///
/// The owner thread holds its own `Arc<RealmQueue>`, so dropping the last
/// handle must signal the queue explicitly instead of relying on an mpsc
/// sender disconnect.
struct RealmCommandSender {
    queue: Arc<RealmQueue>,
}

impl RealmCommandSender {
    fn try_send(&self, command: RealmCommand) -> Result<(), RealmQueueSendError> {
        self.queue.try_send(command)
    }

    fn close(&self) {
        self.queue.close();
    }
}

impl Drop for RealmCommandSender {
    fn drop(&mut self) {
        self.queue.close();
    }
}

struct LoadCommand {
    source: String,
    chunk_name: String,
    module_root: Option<PathBuf>,
    context: CallContext,
    response: Arc<ResponseSlot<Result<LuaRegistrations, LuaHostError>>>,
}

struct EvalCommand {
    source: String,
    chunk_name: String,
    context: CallContext,
    response: Arc<ResponseSlot<Result<HostValue, LuaHostError>>>,
}

struct CallCommand {
    kind: CallKind,
    callback: CallbackId,
    arguments: HostValue,
    context: CallContext,
    response: Arc<ResponseSlot<Result<HostValue, LuaHostError>>>,
}

/// What one realm callback invocation represents.
///
/// The kind selects the stable missing-callback and callback-failure codes
/// while all invocations share the same bounded command path and value
/// conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallKind {
    Callback,
    UiView,
    UiAction,
}

impl CallKind {
    const fn missing_code(self) -> LuaHostErrorCode {
        match self {
            Self::Callback => LuaHostErrorCode::CallbackNotFound,
            Self::UiView => LuaHostErrorCode::UiViewNotFound,
            Self::UiAction => LuaHostErrorCode::UiActionNotFound,
        }
    }

    const fn failure_code(self) -> LuaHostErrorCode {
        match self {
            Self::Callback => LuaHostErrorCode::CallbackFailed,
            Self::UiView => LuaHostErrorCode::UiViewFailed,
            Self::UiAction => LuaHostErrorCode::UiActionFailed,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Callback => "Lua callback",
            Self::UiView => "Lua UI view callback",
            Self::UiAction => "Lua UI action callback",
        }
    }

    const fn is_ui(self) -> bool {
        !matches!(self, Self::Callback)
    }
}

pub(crate) struct SdkState {
    pub(crate) dispatcher: Arc<dyn HostDispatcher>,
    pub(crate) callbacks: Mutex<BTreeMap<CallbackId, RegistryKey>>,
    pub(crate) collecting: Mutex<Option<LuaRegistrations>>,
    pub(crate) current: Mutex<Option<CallContext>>,
    pub(crate) next_callback: AtomicU64,
    pub(crate) value_limits: ValueLimits,
    pub(crate) tasks: TaskRuntime,
    pub(crate) streams: StreamRuntime,
    pub(crate) modules: crate::module::ModuleLoader,
}

impl SdkState {
    fn new(dispatcher: Arc<dyn HostDispatcher>, limits: RealmLimits, wake: Arc<AsyncWake>) -> Self {
        Self {
            dispatcher,
            callbacks: Mutex::new(BTreeMap::new()),
            collecting: Mutex::new(None),
            current: Mutex::new(None),
            next_callback: AtomicU64::new(1),
            value_limits: limits.value_limits,
            tasks: TaskRuntime::new(limits.max_tasks, wake),
            streams: StreamRuntime::new(limits.max_streams, limits.max_stream_items),
            modules: crate::module::ModuleLoader::new(limits.max_module_bytes),
        }
    }

    pub(crate) fn next_callback(&self) -> CallbackId {
        self.next_callback.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn current_context(&self) -> Option<CallContext> {
        lock(&self.current).clone()
    }
}

/// The shared instruction budget of one realm.
///
/// The hook is installed globally so Lua task coroutines inherit it. The
/// `exceeded` flag is sticky for a turn: a script that catches the hook error
/// with `pcall` or a coroutine resume cannot erase the fact that the budget
/// was exhausted.
pub(crate) struct InstructionMeter {
    limit: u64,
    interval: u32,
    executed: AtomicU64,
    exceeded: AtomicBool,
}

impl InstructionMeter {
    fn new(limit: u64, interval: u32) -> Self {
        Self {
            limit,
            interval,
            executed: AtomicU64::new(0),
            exceeded: AtomicBool::new(false),
        }
    }

    fn reset(&self) {
        self.executed.store(0, Ordering::Release);
        self.exceeded.store(false, Ordering::Release);
    }

    fn tick(&self) -> bool {
        let executed = self
            .executed
            .fetch_add(u64::from(self.interval), Ordering::AcqRel)
            + u64::from(self.interval);
        if executed > self.limit {
            self.exceeded.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Returns whether the budget was exhausted during the current turn.
    pub(crate) fn exceeded(&self) -> bool {
        self.exceeded.load(Ordering::Acquire)
    }
}

fn realm_thread(
    limits: RealmLimits,
    dispatcher: Arc<dyn HostDispatcher>,
    shared: Arc<RealmShared>,
    commands: Arc<RealmQueue>,
    trust_mode: RealmTrustMode,
    ready: SyncSender<Result<(), LuaHostError>>,
) {
    *lock(&shared.owner_thread) = Some(std::thread::current().id());
    let lua = match new_lua_state(trust_mode) {
        Ok(lua) => lua,
        Err(error) => {
            let _sent = ready.send(Err(error));
            return;
        }
    };

    if let Err(error) = enforce_memory_limit(&lua, limits.max_memory_bytes) {
        shared.failed.store(true, Ordering::Release);
        let _sent = ready.send(Err(error));
        return;
    }

    let meter = Arc::new(InstructionMeter::new(
        limits.max_instructions,
        limits.instruction_check_interval,
    ));
    let sdk_state = {
        let signal: Arc<dyn AsyncWakeSignal> = Arc::new(RealmAsyncSignal {
            shared: Arc::clone(&shared),
            queue: Arc::clone(&commands),
            owner: std::thread::current().id(),
        });
        let wake = Arc::new(AsyncWake::new(signal));
        Arc::new(SdkState::new(dispatcher, limits, wake))
    };
    if let Err(error) = sdk::install(&lua, Arc::clone(&sdk_state), &meter, trust_mode) {
        shared.failed.store(true, Ordering::Release);
        let _sent = ready.send(Err(error));
        return;
    }

    // The trusted SDK prelude runs before the user instruction hook is
    // installed so a very small realm budget cannot be consumed by SDK setup.
    if let Err(error) = install_instruction_hook(&lua, &meter) {
        shared.failed.store(true, Ordering::Release);
        let _sent = ready.send(Err(error));
        return;
    }
    meter.reset();

    let _sent = ready.send(Ok(()));
    let mut fatal = false;
    while let Some(command) = commands.recv() {
        match command {
            RealmCommand::Load(command) => {
                let mut result = run_load(&lua, &sdk_state, &meter, &command);
                if is_fatal(&result) {
                    fatal = true;
                } else if !shared.closed.load(Ordering::Acquire) {
                    if let Err(error) = drain_tasks(&lua, &sdk_state, &meter, &shared) {
                        result = Err(error);
                        fatal = true;
                    }
                }
                if fatal {
                    shared.failed.store(true, Ordering::Release);
                }
                command.response.complete(result);
            }
            RealmCommand::Eval(command) => {
                let mut result = run_eval(&lua, &sdk_state, &meter, &command);
                if is_fatal(&result) {
                    fatal = true;
                } else if !shared.closed.load(Ordering::Acquire) {
                    if let Err(error) = drain_tasks(&lua, &sdk_state, &meter, &shared) {
                        result = Err(error);
                        fatal = true;
                    }
                }
                if fatal {
                    shared.failed.store(true, Ordering::Release);
                }
                command.response.complete(result);
            }
            RealmCommand::Call(command) => {
                let mut result = run_call(&lua, &sdk_state, &meter, &command);
                if is_fatal(&result) {
                    fatal = true;
                } else if !shared.closed.load(Ordering::Acquire) {
                    if let Err(error) = drain_tasks(&lua, &sdk_state, &meter, &shared) {
                        result = Err(error);
                        fatal = true;
                    }
                }
                if fatal {
                    shared.failed.store(true, Ordering::Release);
                }
                command.response.complete(result);
            }
            RealmCommand::ReleaseCallback(callback) => {
                let removed = lock(&sdk_state.callbacks).remove(&callback);
                drop(removed);
                if !shared.closed.load(Ordering::Acquire) {
                    meter.reset();
                    if let Err(_error) = drain_tasks(&lua, &sdk_state, &meter, &shared) {
                        fatal = true;
                        shared.failed.store(true, Ordering::Release);
                    }
                }
            }
            RealmCommand::AsyncWake => {
                meter.reset();
                if let Err(_error) = drain_tasks(&lua, &sdk_state, &meter, &shared) {
                    fatal = true;
                    shared.failed.store(true, Ordering::Release);
                }
            }
        }
        if fatal {
            break;
        }
    }

    // Closing before the drain makes a concurrent try_send fail with a closed
    // queue instead of adding a command after the final drain.
    commands.close();
    sdk_state.tasks.shutdown();
    sdk_state.streams.shutdown();
    sdk_state.modules.clear(&lua);
    lock(&sdk_state.current).take();
    lock(&sdk_state.collecting).take();
    lock(&sdk_state.callbacks).clear();
    fail_queued_commands(&commands);
}

struct RealmAsyncSignal {
    shared: Arc<RealmShared>,
    queue: Arc<RealmQueue>,
    owner: ThreadId,
}

impl AsyncWakeSignal for RealmAsyncSignal {
    fn is_owner_thread(&self) -> bool {
        std::thread::current().id() == self.owner
    }

    fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire) || self.shared.failed.load(Ordering::Acquire)
    }

    fn notify(&self) {
        match self.queue.try_send(RealmCommand::AsyncWake) {
            Ok(()) | Err(RealmQueueSendError::Closed) => {}
            Err(RealmQueueSendError::Full) => self.queue.notify_wake(),
        }
    }
}

/// Drains wake events and every runnable task step in the current turn.
///
/// The instruction meter is not reset here: all coroutines resumed during one
/// command or host wake share the same realm budget. A closed realm stops the
/// drain before touching task state again so close and unload never wait for
/// remaining tasks.
fn drain_tasks(
    lua: &Lua,
    state: &Arc<SdkState>,
    meter: &InstructionMeter,
    shared: &Arc<RealmShared>,
) -> Result<(), LuaHostError> {
    loop {
        if shared.closed.load(Ordering::Acquire) || shared.failed.load(Ordering::Acquire) {
            return Ok(());
        }
        state.tasks.process_wake_events();
        let Some(task_id) = state.tasks.next_ready() else {
            return Ok(());
        };
        state.tasks.run_ready_task(lua, state, meter, task_id)?;
    }
}

/// Answers every command that was accepted but will never run.
///
/// A fatal limit stops the owner thread before the queue drains; every
/// remaining response is completed so that no caller waits forever.
fn fail_queued_commands(commands: &RealmQueue) {
    while let Some(command) = commands.try_recv() {
        match command {
            RealmCommand::Load(command) => command.response.complete(Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the Lua realm stopped before this load ran",
            ))),
            RealmCommand::Eval(command) => command.response.complete(Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the Lua realm stopped before this evaluation ran",
            ))),
            RealmCommand::Call(command) => command.response.complete(Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the Lua realm stopped before this callback ran",
            ))),
            RealmCommand::ReleaseCallback(_) | RealmCommand::AsyncWake => {}
        }
    }
}

fn new_lua_state(trust_mode: RealmTrustMode) -> Result<Lua, LuaHostError> {
    let libraries = trust_mode.standard_libraries()?;
    Lua::new_with(libraries, LuaOptions::default()).map_err(|error| {
        LuaHostError::new(
            LuaHostErrorCode::Internal,
            format!("creating the Lua state failed: {error}"),
        )
    })
}

fn install_instruction_hook(lua: &Lua, meter: &Arc<InstructionMeter>) -> Result<(), LuaHostError> {
    let hook_meter = Arc::clone(meter);
    // A per-thread hook does not cover Lua-created coroutines. The global hook
    // is inherited by every Lua thread (including tracked task coroutines) and
    // evaluates the shared realm meter, so coroutine code cannot escape the
    // instruction budget.
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(meter.interval),
        move |_lua, _debug| {
            if hook_meter.tick() {
                Err(mlua::Error::runtime(
                    "the realm instruction budget was exhausted",
                ))
            } else {
                Ok(VmState::Continue)
            }
        },
    )
    .map_err(|error| {
        LuaHostError::new(
            LuaHostErrorCode::Internal,
            format!("installing the instruction hook failed: {error}"),
        )
    })
}

fn enforce_memory_limit(lua: &Lua, max_memory_bytes: usize) -> Result<(), LuaHostError> {
    lua.set_memory_limit(max_memory_bytes)
        .map(|_previous| ())
        .map_err(|error| classify_mlua_error(error, LuaHostErrorCode::MemoryLimit))
}

fn run_load(
    lua: &Lua,
    state: &Arc<SdkState>,
    meter: &InstructionMeter,
    command: &LoadCommand,
) -> Result<LuaRegistrations, LuaHostError> {
    meter.reset();
    *lock(&state.current) = Some(command.context.clone());
    state.modules.configure(lua, command.module_root.clone());
    *lock(&state.collecting) = Some(LuaRegistrations::default());
    // A failed entry load drops its staged batch, so the callbacks it
    // registered must be dropped with it. Callback ids are realm-local and
    // monotonic, so every id allocated at or above this mark belongs to this
    // load and never to an earlier successful one. Tasks and streams created
    // by a failed load are rolled back the same way.
    let first_callback = state.next_callback.load(Ordering::Relaxed);
    let task_mark = state.tasks.next_mark();
    let stream_mark = state.streams.next_mark();
    let result = lua
        .load(&command.source)
        .set_name(&command.chunk_name)
        .exec();
    let batch = lock(&state.collecting).take().unwrap_or_default();
    lock(&state.current).take();
    if meter.exceeded() {
        let mut callbacks = lock(&state.callbacks);
        callbacks.retain(|id, _| *id < first_callback);
        drop(callbacks);
        state.tasks.rollback_from(task_mark);
        state.streams.rollback_from(stream_mark);
        state.modules.clear(lua);
        return Err(instruction_limit_error());
    }
    match result {
        Ok(()) => Ok(batch),
        Err(error) => {
            let mut callbacks = lock(&state.callbacks);
            callbacks.retain(|id, _| *id < first_callback);
            drop(callbacks);
            state.tasks.rollback_from(task_mark);
            state.streams.rollback_from(stream_mark);
            state.modules.clear(lua);
            Err(classify_mlua_error(error, LuaHostErrorCode::PackageInvalid))
        }
    }
}

fn run_eval(
    lua: &Lua,
    state: &Arc<SdkState>,
    meter: &InstructionMeter,
    command: &EvalCommand,
) -> Result<HostValue, LuaHostError> {
    meter.reset();
    *lock(&state.current) = Some(command.context.clone());
    let result = lua
        .load(&command.source)
        .set_name(&command.chunk_name)
        .eval::<Value>();
    lock(&state.current).take();
    if meter.exceeded() {
        return Err(instruction_limit_error());
    }
    match result {
        Ok(value) => from_lua(value, &state.value_limits),
        Err(error) => Err(classify_mlua_error(error, LuaHostErrorCode::CallbackFailed)),
    }
}

fn run_call(
    lua: &Lua,
    state: &Arc<SdkState>,
    meter: &InstructionMeter,
    command: &CallCommand,
) -> Result<HostValue, LuaHostError> {
    validate_host_value(&command.arguments, &state.value_limits)?;
    meter.reset();
    let function = {
        let callbacks = lock(&state.callbacks);
        let key = callbacks.get(&command.callback).ok_or_else(|| {
            LuaHostError::new(
                command.kind.missing_code(),
                format!(
                    "{} {} is not registered",
                    command.kind.label(),
                    command.callback
                ),
            )
        })?;
        lua.registry_value::<Function>(key).map_err(|error| {
            LuaHostError::new(
                command.kind.missing_code(),
                format!(
                    "{} {} could not be read: {error}",
                    command.kind.label(),
                    command.callback
                ),
            )
        })?
    };
    let arguments = to_lua(lua, &command.arguments)?;
    *lock(&state.current) = Some(command.context.clone());
    let result = function.call::<Value>(arguments);
    lock(&state.current).take();
    if meter.exceeded() {
        return Err(instruction_limit_error());
    }
    match result {
        Ok(value) => from_lua(value, &state.value_limits)
            .map_err(|error| classify_return_error(command.kind, error)),
        Err(error) => Err(classify_mlua_error(error, command.kind.failure_code())),
    }
}

/// Maps a return conversion failure to the invocation's stable failure code.
///
/// A plain callback keeps its existing `VALUE_INVALID` or
/// `VALUE_LIMIT_EXCEEDED` classification. A UI view or action callback maps
/// every invalid return value to `UI_VIEW_FAILED` or `UI_ACTION_FAILED` while
/// keeping the conversion reason in the message.
fn classify_return_error(kind: CallKind, error: LuaHostError) -> LuaHostError {
    if !kind.is_ui() || error.code() == kind.failure_code() {
        return error;
    }
    LuaHostError::new(
        kind.failure_code(),
        format!(
            "the {} returned an invalid value: {}",
            kind.label(),
            error.message()
        ),
    )
}

fn is_fatal<T>(result: &Result<T, LuaHostError>) -> bool {
    match result {
        Err(error) => matches!(
            error.code(),
            LuaHostErrorCode::InstructionLimit | LuaHostErrorCode::MemoryLimit
        ),
        Ok(_) => false,
    }
}

pub(crate) fn instruction_limit_error() -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::InstructionLimit,
        "the realm instruction budget was exhausted",
    )
}

pub(crate) fn classify_mlua_error(error: mlua::Error, fallback: LuaHostErrorCode) -> LuaHostError {
    if let Some(external) = error.downcast_ref::<LuaHostError>() {
        return external.clone();
    }
    match error {
        mlua::Error::MemoryError(message) => {
            LuaHostError::new(LuaHostErrorCode::MemoryLimit, message)
        }
        mlua::Error::SyntaxError { message, .. } => {
            LuaHostError::new(LuaHostErrorCode::PackageInvalid, message)
        }
        other => LuaHostError::new(fallback, other.to_string()),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{HostDispatcher, HostLlmRequest, HostLlmResponse};
    use std::sync::mpsc::channel;
    use std::time::Duration;

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = Box::pin(future);
        loop {
            let waker = std::task::Waker::from(Arc::new(ThreadWaker(std::thread::current())));
            let mut context = Context::from_waker(&waker);
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    struct ThreadWaker(std::thread::Thread);

    impl std::task::Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    #[test]
    fn limits_reject_zero_budgets() {
        for limits in [
            RealmLimits {
                max_memory_bytes: 0,
                ..RealmLimits::default()
            },
            RealmLimits {
                max_instructions: 0,
                ..RealmLimits::default()
            },
            RealmLimits {
                queue_capacity: 0,
                ..RealmLimits::default()
            },
            RealmLimits {
                max_tasks: 0,
                ..RealmLimits::default()
            },
            RealmLimits {
                max_streams: 0,
                ..RealmLimits::default()
            },
            RealmLimits {
                max_stream_items: 0,
                ..RealmLimits::default()
            },
            RealmLimits {
                max_module_bytes: 0,
                ..RealmLimits::default()
            },
        ] {
            assert_eq!(
                limits.validate().map_err(|error| error.code()),
                Err(LuaHostErrorCode::InvalidConfig)
            );
        }
    }

    fn test_lua() -> Lua {
        let libraries = match RealmTrustMode::AppManaged.standard_libraries() {
            Ok(libraries) => libraries,
            Err(error) => panic!("the test standard libraries must be available: {error}"),
        };
        match Lua::new_with(libraries, LuaOptions::default()) {
            Ok(lua) => lua,
            Err(error) => panic!("the test Lua state did not start: {error}"),
        }
    }

    #[test]
    fn a_global_instruction_hook_counts_lua_created_coroutines() {
        let lua = test_lua();
        let meter = Arc::new(InstructionMeter::new(5_000, 100));
        if let Err(error) = install_instruction_hook(&lua, &meter) {
            panic!("the global hook was not installed: {error}");
        }
        let result = lua
            .load(
                r#"
                local co = coroutine.create(function()
                    while true do end
                end)
                local ok = coroutine.resume(co)
                local caught = pcall(function()
                    while true do end
                end)
                return ok == false and caught == false
                "#,
            )
            .eval::<bool>();
        assert!(meter.exceeded());
        assert_eq!(result.ok(), Some(true));
    }

    #[test]
    fn a_coroutine_yield_and_resume_round_trips_map_to_one_thread() {
        let lua = test_lua();
        let value = lua
            .load(
                r#"
                local co = coroutine.create(function(a)
                    local b = coroutine.yield(a + 1)
                    return b * 2
                end)
                local ok, first = coroutine.resume(co, 4)
                local ok_second, second = coroutine.resume(co, 21)
                return ok and ok_second and first == 5 and second == 42
                "#,
            )
            .eval::<bool>();
        assert_eq!(value.ok(), Some(true));
    }

    fn queued_eval() -> RealmCommand {
        RealmCommand::Eval(EvalCommand {
            source: "return 1".to_owned(),
            chunk_name: "@test/queued".to_owned(),
            context: CallContext::new(),
            response: Arc::new(ResponseSlot::new()),
        })
    }

    #[test]
    fn closing_a_full_queue_does_not_need_a_free_slot() {
        let queue = RealmQueue::new(1);
        assert!(queue.try_send(queued_eval()).is_ok());
        assert!(matches!(
            queue.try_send(queued_eval()),
            Err(RealmQueueSendError::Full)
        ));

        queue.close();

        assert!(matches!(
            queue.try_send(queued_eval()),
            Err(RealmQueueSendError::Closed)
        ));
        assert!(queue.try_recv().is_some());
        assert!(queue.recv().is_none());
    }

    #[test]
    fn a_full_queue_wake_is_delivered_after_the_release_backlog() {
        let queue = RealmQueue::new(1);
        assert!(queue.try_send(RealmCommand::ReleaseCallback(7)).is_ok());
        assert!(matches!(
            queue.try_send(queued_eval()),
            Err(RealmQueueSendError::Full)
        ));
        queue.notify_wake();
        assert!(matches!(
            queue.recv(),
            Some(RealmCommand::ReleaseCallback(7))
        ));
        assert!(matches!(queue.recv(), Some(RealmCommand::AsyncWake)));
        queue.close();
        assert!(queue.recv().is_none());
    }

    #[test]
    fn a_future_completes_from_another_thread() {
        let slot = Arc::new(ResponseSlot::new());
        let future = RealmFuture::new(Arc::clone(&slot));
        let (done, wait) = channel();
        let sender = std::thread::spawn(move || {
            slot.complete(7);
            let _sent = done.send(());
        });
        let _received = wait.recv();
        let output = block_on(future);
        assert_eq!(output, 7);
        let _joined = sender.join();
    }

    struct RecordingDispatcher {
        finished: Arc<(Mutex<bool>, Condvar)>,
    }

    impl HostDispatcher for RecordingDispatcher {
        fn generate(
            &self,
            _request: HostLlmRequest,
            _context: &CallContext,
        ) -> Result<HostLlmResponse, LuaHostError> {
            Err(LuaHostError::new(
                LuaHostErrorCode::HostUnavailable,
                "the recording dispatcher has no model provider",
            ))
        }

        fn invoke_tool(
            &self,
            _name: &str,
            _arguments: &HostValue,
            _context: &CallContext,
        ) -> Result<HostValue, LuaHostError> {
            Err(LuaHostError::new(
                LuaHostErrorCode::HostUnavailable,
                "the recording dispatcher has no tools",
            ))
        }
    }

    impl Drop for RecordingDispatcher {
        fn drop(&mut self) {
            let mut finished = lock(&self.finished.0);
            *finished = true;
            self.finished.1.notify_all();
        }
    }

    struct TestUserdata;

    impl mlua::UserData for TestUserdata {}

    struct TestWakeSignal;

    impl AsyncWakeSignal for TestWakeSignal {
        fn is_owner_thread(&self) -> bool {
            true
        }

        fn is_closed(&self) -> bool {
            false
        }

        fn notify(&self) {}
    }

    fn test_state(dispatcher: Arc<dyn HostDispatcher>) -> Arc<SdkState> {
        let signal: Arc<dyn AsyncWakeSignal> = Arc::new(TestWakeSignal);
        Arc::new(SdkState::new(
            dispatcher,
            RealmLimits::default(),
            Arc::new(AsyncWake::new(signal)),
        ))
    }

    fn ui_call_command(kind: CallKind, callback: CallbackId) -> CallCommand {
        CallCommand {
            kind,
            callback,
            arguments: HostValue::Null,
            context: CallContext::new(),
            response: Arc::new(ResponseSlot::new()),
        }
    }

    #[test]
    fn a_ui_view_callback_returning_userdata_fails_without_stopping_the_realm() {
        let lua = test_lua();
        let finished = Arc::new((Mutex::new(false), Condvar::new()));
        let dispatcher: Arc<dyn HostDispatcher> = Arc::new(RecordingDispatcher {
            finished: Arc::clone(&finished),
        });
        let state = test_state(dispatcher);
        let meter = InstructionMeter::new(100_000, 100);

        let userdata = match lua.create_any_userdata(TestUserdata) {
            Ok(userdata) => userdata,
            Err(error) => panic!("the test userdata was not created: {error}"),
        };
        if let Err(error) = lua.globals().set("secret", userdata) {
            panic!("the test userdata global was not set: {error}");
        }
        let bad = match lua
            .load("return function() return secret end")
            .eval::<Function>()
        {
            Ok(function) => function,
            Err(error) => panic!("the bad callback was not created: {error}"),
        };
        let bad_key = match lua.create_registry_value(bad) {
            Ok(key) => key,
            Err(error) => panic!("the bad callback was not registered: {error}"),
        };
        let _previous = lock(&state.callbacks).insert(1, bad_key);
        let good = match lua
            .load("return function() return { ok = true } end")
            .eval::<Function>()
        {
            Ok(function) => function,
            Err(error) => panic!("the good callback was not created: {error}"),
        };
        let good_key = match lua.create_registry_value(good) {
            Ok(key) => key,
            Err(error) => panic!("the good callback was not registered: {error}"),
        };
        let _previous = lock(&state.callbacks).insert(2, good_key);

        let error = match run_call(&lua, &state, &meter, &ui_call_command(CallKind::UiView, 1)) {
            Ok(value) => panic!("userdata must be rejected, got {value:?}"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::UiViewFailed);
        assert!(
            error.message().contains("userdata"),
            "the userdata failure reason was lost: {}",
            error.message()
        );

        let value = match run_call(&lua, &state, &meter, &ui_call_command(CallKind::UiView, 2)) {
            Ok(value) => value,
            Err(error) => panic!("the realm did not survive the invalid userdata return: {error}"),
        };
        assert_eq!(value.get("ok"), Some(&HostValue::Bool(true)));
    }

    #[test]
    fn dropping_the_last_realm_handle_stops_the_owner_thread() {
        let finished = Arc::new((Mutex::new(false), Condvar::new()));
        let dispatcher = Arc::new(RecordingDispatcher {
            finished: Arc::clone(&finished),
        });
        let host = crate::LuaHost::new(dispatcher.clone());
        let realm = match host.start_realm() {
            Ok(realm) => realm,
            Err(error) => panic!("the realm did not start: {error}"),
        };

        drop(host);
        drop(realm);
        drop(dispatcher);

        let stopped = lock(&finished.0);
        let (stopped, _timeout) =
            match finished
                .1
                .wait_timeout_while(stopped, Duration::from_secs(10), |stopped| !*stopped)
            {
                Ok(result) => result,
                Err(poisoned) => poisoned.into_inner(),
            };
        assert!(
            *stopped,
            "the realm owner thread did not stop after its last handle was dropped"
        );
    }
}
