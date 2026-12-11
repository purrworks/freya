//! Realm ownership, bounded command scheduling and Lua execution.
//!
//! One [`RealmHandle`] owns exactly one Lua 5.4 state through one dedicated
//! thread. The thread is the only place the state is touched. Other threads
//! submit bounded commands and wait on a completion notification; they never
//! hold a Lua value, poll a flag or re-enter the realm.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::thread::JoinHandle;

use mlua::{Function, HookTriggers, Lua, LuaOptions, RegistryKey, StdLib, Value, VmState};

use crate::bridge::{CallContext, HostDispatcher};
use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::package::PackageSource;
use crate::sdk;
use crate::value::{from_lua, to_lua, HostValue, ValueLimits};

const INSTRUCTION_LIMIT_MARKER: &str = "freya.instruction-limit";

/// One registered Lua callback identity. It is meaningful only inside the
/// realm that allocated it.
pub(crate) type CallbackId = u64;

/// The resource budget of one realm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RealmLimits {
    /// Maximum Lua heap bytes.
    pub max_memory_bytes: usize,
    /// Maximum executed Lua instructions per top-level invocation.
    pub max_instructions: u64,
    /// How often the instruction hook runs.
    pub instruction_check_interval: u32,
    /// Capacity of the inbound command queue.
    pub queue_capacity: usize,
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
        {
            return Err(LuaHostError::new(
                LuaHostErrorCode::InvalidConfig,
                "realm memory, instruction, hook and queue limits must be greater than zero",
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

    pub(crate) fn ready(value: T) -> Self {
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
    commands: SyncSender<RealmCommand>,
}

impl RealmHandle {
    /// Starts one App Managed Lua 5.4 realm on its own thread.
    pub(crate) fn start(
        limits: RealmLimits,
        dispatcher: Arc<dyn HostDispatcher>,
    ) -> Result<Self, LuaHostError> {
        limits.validate()?;
        let (commands, receiver) = sync_channel(limits.queue_capacity);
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
            .spawn(move || realm_thread(limits, dispatcher, thread_shared, receiver, ready_sender))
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
            Ok(()) => Ok(Self { shared, commands }),
            Err(error) => {
                shared.closed.store(true, Ordering::Release);
                shared.failed.store(true, Ordering::Release);
                join_thread(&shared);
                Err(error)
            }
        }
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
    /// A call that was already queued before the close may still run. The
    /// bounded queue means the close request cannot overtake queued work.
    pub fn close(&self) {
        if self.shared.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Marking the handle closed first is what makes new calls fail
        // immediately; this send only lets the thread release its Lua state.
        let _sent = self.commands.send(RealmCommand::Close);
    }

    /// Closes the realm and waits for its thread to release the Lua state.
    ///
    /// A caller must not invoke this from inside the realm's own thread.
    pub fn shutdown(&self) {
        self.close();
        join_thread(&self.shared);
    }

    pub(crate) fn load(
        &self,
        source: &PackageSource,
        context: CallContext,
    ) -> RealmFuture<Result<RegistrationBatch, LuaHostError>> {
        let (code, chunk_name) = match source.read() {
            Ok(source) => source,
            Err(error) => {
                let response = Arc::new(ResponseSlot::new());
                response.complete(Err(error));
                return RealmFuture::new(response);
            }
        };
        let response = Arc::new(ResponseSlot::new());
        let command = RealmCommand::Load(LoadCommand {
            source: code,
            chunk_name,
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

    pub(crate) fn call_callback(
        &self,
        callback: CallbackId,
        arguments: HostValue,
        context: CallContext,
    ) -> RealmFuture<Result<HostValue, LuaHostError>> {
        let response = Arc::new(ResponseSlot::new());
        let command = RealmCommand::Call(CallCommand {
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
            Err(TrySendError::Full(_)) => Err(LuaHostError::new(
                LuaHostErrorCode::QueueFull,
                "the Lua realm command queue is full",
            )),
            Err(TrySendError::Disconnected(_)) => Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the Lua realm thread has stopped",
            )),
        }
    }
}

pub(crate) fn ready_error<T>(error: LuaHostError) -> Result<T, LuaHostError> {
    Err(error)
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
    Close,
}

struct LoadCommand {
    source: String,
    chunk_name: String,
    context: CallContext,
    response: Arc<ResponseSlot<Result<RegistrationBatch, LuaHostError>>>,
}

struct EvalCommand {
    source: String,
    chunk_name: String,
    context: CallContext,
    response: Arc<ResponseSlot<Result<HostValue, LuaHostError>>>,
}

struct CallCommand {
    callback: CallbackId,
    arguments: HostValue,
    context: CallContext,
    response: Arc<ResponseSlot<Result<HostValue, LuaHostError>>>,
}

#[derive(Default)]
pub(crate) struct RegistrationBatch {
    pub(crate) services: Vec<(String, CallbackId)>,
    pub(crate) tools: Vec<LuaToolRegistration>,
    pub(crate) events: Vec<(String, CallbackId)>,
    pub(crate) commands: Vec<(String, CallbackId)>,
}

pub(crate) struct LuaToolRegistration {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) input_schema: serde_json::Value,
    pub(crate) callback: CallbackId,
}

pub(crate) struct SdkState {
    pub(crate) dispatcher: Arc<dyn HostDispatcher>,
    pub(crate) callbacks: Mutex<BTreeMap<CallbackId, RegistryKey>>,
    pub(crate) collecting: Mutex<Option<RegistrationBatch>>,
    pub(crate) current: Mutex<Option<CallContext>>,
    pub(crate) next_callback: AtomicU64,
    pub(crate) value_limits: ValueLimits,
}

impl SdkState {
    fn new(dispatcher: Arc<dyn HostDispatcher>, value_limits: ValueLimits) -> Self {
        Self {
            dispatcher,
            callbacks: Mutex::new(BTreeMap::new()),
            collecting: Mutex::new(None),
            current: Mutex::new(None),
            next_callback: AtomicU64::new(1),
            value_limits,
        }
    }

    pub(crate) fn next_callback(&self) -> CallbackId {
        self.next_callback.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn current_context(&self) -> Option<CallContext> {
        lock(&self.current).clone()
    }
}

struct InstructionMeter {
    limit: u64,
    interval: u32,
    executed: AtomicU64,
}

impl InstructionMeter {
    fn new(limit: u64, interval: u32) -> Self {
        Self {
            limit,
            interval,
            executed: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.executed.store(0, Ordering::Release);
    }

    fn tick(&self) -> bool {
        let executed = self
            .executed
            .fetch_add(u64::from(self.interval), Ordering::AcqRel)
            + u64::from(self.interval);
        executed > self.limit
    }
}

fn realm_thread(
    limits: RealmLimits,
    dispatcher: Arc<dyn HostDispatcher>,
    shared: Arc<RealmShared>,
    commands: Receiver<RealmCommand>,
    ready: SyncSender<Result<(), LuaHostError>>,
) {
    *lock(&shared.owner_thread) = Some(std::thread::current().id());
    let lua = match Lua::new_with(
        StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE,
        LuaOptions::default(),
    ) {
        Ok(lua) => lua,
        Err(error) => {
            let _sent = ready.send(Err(LuaHostError::new(
                LuaHostErrorCode::Internal,
                format!("creating the Lua state failed: {error}"),
            )));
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
    if let Err(error) = install_instruction_hook(&lua, &meter) {
        shared.failed.store(true, Ordering::Release);
        let _sent = ready.send(Err(error));
        return;
    }

    let sdk_state = Arc::new(SdkState::new(dispatcher, limits.value_limits));
    if let Err(error) = sdk::install(&lua, Arc::clone(&sdk_state)) {
        shared.failed.store(true, Ordering::Release);
        let _sent = ready.send(Err(error));
        return;
    }

    let _sent = ready.send(Ok(()));
    let mut fatal = false;
    while let Ok(command) = commands.recv() {
        match command {
            RealmCommand::Load(command) => {
                let result = run_load(&lua, &sdk_state, &meter, &command);
                if is_fatal(&result) {
                    fatal = true;
                }
                command.response.complete(result);
            }
            RealmCommand::Eval(command) => {
                let result = run_eval(&lua, &sdk_state, &meter, &command);
                if is_fatal(&result) {
                    fatal = true;
                }
                command.response.complete(result);
            }
            RealmCommand::Call(command) => {
                let result = run_call(&lua, &sdk_state, &meter, &command);
                if is_fatal(&result) {
                    fatal = true;
                }
                command.response.complete(result);
            }
            RealmCommand::Close => break,
        }
        if fatal {
            shared.failed.store(true, Ordering::Release);
            break;
        }
    }

    lock(&sdk_state.current).take();
    lock(&sdk_state.collecting).take();
    lock(&sdk_state.callbacks).clear();
    fail_queued_commands(&commands);
}

/// Answers every command that was accepted but will never run.
///
/// A fatal limit or a queued close must not leave a caller waiting on a
/// response slot that the owner thread will never complete.
fn fail_queued_commands(commands: &Receiver<RealmCommand>) {
    while let Ok(command) = commands.try_recv() {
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
            RealmCommand::Close => {}
        }
    }
}

fn install_instruction_hook(lua: &Lua, meter: &Arc<InstructionMeter>) -> Result<(), LuaHostError> {
    let hook_meter = Arc::clone(meter);
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(meter.interval),
        move |_lua, _debug| {
            if hook_meter.tick() {
                Err(mlua::Error::runtime(INSTRUCTION_LIMIT_MARKER))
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
) -> Result<RegistrationBatch, LuaHostError> {
    meter.reset();
    *lock(&state.current) = Some(command.context.clone());
    *lock(&state.collecting) = Some(RegistrationBatch::default());
    let result = lua
        .load(&command.source)
        .set_name(&command.chunk_name)
        .exec();
    let batch = lock(&state.collecting).take().unwrap_or_default();
    lock(&state.current).take();
    match result {
        Ok(()) => Ok(batch),
        Err(error) => Err(classify_mlua_error(error, LuaHostErrorCode::PackageInvalid)),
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
    meter.reset();
    let function = {
        let callbacks = lock(&state.callbacks);
        let key = callbacks.get(&command.callback).ok_or_else(|| {
            LuaHostError::new(
                LuaHostErrorCode::CallbackNotFound,
                format!("Lua callback {} is not registered", command.callback),
            )
        })?;
        lua.registry_value::<Function>(key).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::CallbackNotFound,
                format!(
                    "Lua callback {} could not be read: {error}",
                    command.callback
                ),
            )
        })?
    };
    let arguments = to_lua(lua, &command.arguments)?;
    *lock(&state.current) = Some(command.context.clone());
    let result = function.call::<Value>(arguments);
    lock(&state.current).take();
    match result {
        Ok(value) => from_lua(value, &state.value_limits),
        Err(error) => Err(classify_mlua_error(error, LuaHostErrorCode::CallbackFailed)),
    }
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

fn classify_mlua_error(error: mlua::Error, fallback: LuaHostErrorCode) -> LuaHostError {
    if let Some(external) = error.downcast_ref::<LuaHostError>() {
        return external.clone();
    }
    match error {
        mlua::Error::MemoryError(message) => {
            LuaHostError::new(LuaHostErrorCode::MemoryLimit, message)
        }
        mlua::Error::RuntimeError(message) if message.contains(INSTRUCTION_LIMIT_MARKER) => {
            LuaHostError::new(LuaHostErrorCode::InstructionLimit, message)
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
    use std::sync::mpsc::channel;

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
        let limits = RealmLimits {
            max_memory_bytes: 0,
            ..RealmLimits::default()
        };
        assert_eq!(
            limits.validate().map_err(|error| error.code()),
            Err(LuaHostErrorCode::InvalidConfig)
        );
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
}
