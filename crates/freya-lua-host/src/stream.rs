//! Bounded realm-owned streams for `freya.async`.
//!
//! A stream is a bounded FIFO of [`HostValue`] items shared by tasks in one
//! realm. Producers suspend when the buffer is full and consumers suspend when
//! it is empty, so the stream applies backpressure instead of growing without
//! bound. Handles are opaque userdata; a plain table with similar fields is
//! rejected. Closing a stream wakes waiting consumers with end-of-stream and
//! waiting producers with `STREAM_CLOSED`, while already buffered items remain
//! readable.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use mlua::{AnyUserData, Lua, MultiValue, Table, Value};

use crate::error::{LuaHostError, LuaHostErrorCode};
use crate::realm::{classify_mlua_error, SdkState};
use crate::task::{AwaitStart, TaskId, WaitId};
use crate::value::{from_lua, to_lua, HostValue};

/// The default capacity of a stream created without an explicit `capacity`.
const DEFAULT_STREAM_CAPACITY: usize = 16;

/// The opaque userdata behind one Lua stream handle.
pub(crate) struct LuaStreamHandle {
    pub(crate) state: Arc<SdkState>,
    pub(crate) cell: Arc<StreamCell>,
}

pub(crate) struct StreamCell {
    pub(crate) id: u64,
    state: Mutex<StreamCellState>,
}

struct StreamCellState {
    items: VecDeque<HostValue>,
    capacity: usize,
    closed: bool,
    consumers: VecDeque<ConsumerWaiter>,
    producers: VecDeque<ProducerWaiter>,
}

struct ConsumerWaiter {
    task_id: TaskId,
    wait_id: WaitId,
}

struct ProducerWaiter {
    task_id: TaskId,
    wait_id: WaitId,
    item: HostValue,
}

impl StreamCell {
    fn new(id: u64, capacity: usize) -> Self {
        Self {
            id,
            state: Mutex::new(StreamCellState {
                items: VecDeque::new(),
                capacity,
                closed: false,
                consumers: VecDeque::new(),
                producers: VecDeque::new(),
            }),
        }
    }

    /// Removes a cancelled consumer from the waiter queue.
    pub(crate) fn remove_consumer(&self, task_id: TaskId) {
        lock(&self.state)
            .consumers
            .retain(|waiter| waiter.task_id != task_id);
    }

    /// Removes a cancelled producer and drops its pending item.
    pub(crate) fn remove_producer(&self, task_id: TaskId) {
        lock(&self.state)
            .producers
            .retain(|waiter| waiter.task_id != task_id);
    }

    /// Returns whether the stream is closed.
    pub(crate) fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    fn close_for_shutdown(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.items.clear();
        state.consumers.clear();
        state.producers.clear();
    }
}

pub(crate) struct StreamRuntime {
    max_streams: usize,
    max_stream_items: usize,
    open: Mutex<BTreeMap<u64, Arc<StreamCell>>>,
    next_stream: AtomicU64,
}

impl StreamRuntime {
    pub(crate) fn new(max_streams: usize, max_stream_items: usize) -> Self {
        Self {
            max_streams,
            max_stream_items,
            open: Mutex::new(BTreeMap::new()),
            next_stream: AtomicU64::new(1),
        }
    }

    /// Returns the next stream id, used to roll back streams created by a
    /// failed package load.
    pub(crate) fn next_mark(&self) -> u64 {
        self.next_stream.load(Ordering::Relaxed)
    }

    /// Creates one bounded stream handle.
    pub(crate) fn create(
        &self,
        lua: &Lua,
        state: &Arc<SdkState>,
        options: Value,
    ) -> Result<AnyUserData, LuaHostError> {
        let capacity = parse_capacity(options, self.max_stream_items)?;
        let open = lock(&self.open);
        if open.len() >= self.max_streams {
            return Err(LuaHostError::new(
                LuaHostErrorCode::QueueFull,
                format!("the realm already has {} open streams", self.max_streams),
            ));
        }
        let id = self.next_stream.fetch_add(1, Ordering::Relaxed);
        let cell = Arc::new(StreamCell::new(id, capacity));
        drop(open);
        let handle = lua
            .create_userdata(LuaStreamHandle {
                state: Arc::clone(state),
                cell: Arc::clone(&cell),
            })
            .map_err(|error| classify_mlua_error(error, LuaHostErrorCode::Internal))?;
        let _previous = lock(&self.open).insert(id, cell);
        Ok(handle)
    }

    /// Starts one `stream:push(value)` operation.
    pub(crate) fn push_start(
        &self,
        state: &Arc<SdkState>,
        handle: Value,
        item: Value,
    ) -> Result<AwaitStart, LuaHostError> {
        let cell = stream_cell(state, handle)?;
        if matches!(item, Value::Nil) {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                "a stream item cannot be nil",
            ));
        }
        let item = from_lua(item, &state.value_limits)?;
        let mut pending_item = Some(item);
        loop {
            enum PushAction {
                Done,
                Deliver(ConsumerWaiter, HostValue),
                Suspend,
            }
            let action = {
                let mut stream = lock(&cell.state);
                if stream.closed {
                    return Err(stream_closed());
                }
                if stream.items.len() < stream.capacity {
                    if let Some(value) = pending_item.take() {
                        stream.items.push_back(value);
                    }
                    if let Some(waiter) = stream.consumers.pop_front() {
                        match stream.items.pop_front() {
                            Some(value) => PushAction::Deliver(waiter, value),
                            None => PushAction::Done,
                        }
                    } else {
                        PushAction::Done
                    }
                } else {
                    PushAction::Suspend
                }
            };
            match action {
                PushAction::Done => return Ok(AwaitStart::Ready(ready_true())),
                PushAction::Deliver(waiter, value) => {
                    if state.tasks.wake_stream_next(
                        waiter.task_id,
                        waiter.wait_id,
                        Some(value.clone()),
                    ) {
                        return Ok(AwaitStart::Ready(ready_true()));
                    }
                    // A stale waiter means its task was cancelled; restore
                    // the item at the head so FIFO order is preserved and try
                    // the next waiter.
                    lock(&cell.state).items.push_front(value);
                }
                PushAction::Suspend => {
                    if state.tasks.current_task().is_none() {
                        return Err(LuaHostError::new(
                            LuaHostErrorCode::QueueFull,
                            "the stream is full and cannot suspend outside a freya.async task",
                        ));
                    }
                    let (task_id, wait_id) =
                        state.tasks.start_stream_push_wait(Arc::clone(&cell))?;
                    let value = pending_item.take().ok_or_else(|| {
                        LuaHostError::new(
                            LuaHostErrorCode::Internal,
                            "the stream item was lost while suspending",
                        )
                    })?;
                    lock(&cell.state).producers.push_back(ProducerWaiter {
                        task_id,
                        wait_id,
                        item: value,
                    });
                    return Ok(AwaitStart::Pending(wait_id));
                }
            }
        }
    }

    /// Starts one `stream:next()` operation.
    pub(crate) fn next_start(
        &self,
        lua: &Lua,
        state: &Arc<SdkState>,
        handle: Value,
    ) -> Result<AwaitStart, LuaHostError> {
        let cell = stream_cell(state, handle)?;
        enum NextAction {
            Item(HostValue, Option<(TaskId, WaitId)>),
            End,
            Suspend,
        }
        let action = {
            let mut stream = lock(&cell.state);
            if let Some(item) = stream.items.pop_front() {
                let promoted = stream.producers.pop_front().map(|producer| {
                    stream.items.push_back(producer.item);
                    (producer.task_id, producer.wait_id)
                });
                NextAction::Item(item, promoted)
            } else if stream.closed {
                NextAction::End
            } else {
                NextAction::Suspend
            }
        };
        match action {
            NextAction::Item(item, promoted) => {
                if let Some((task_id, wait_id)) = promoted {
                    let _woken = state.tasks.wake_stream_push(task_id, wait_id, Ok(()));
                }
                let value = to_lua(lua, &item)?;
                let mut values = MultiValue::new();
                values.push_back(value);
                Ok(AwaitStart::Ready(values))
            }
            NextAction::End => Ok(AwaitStart::Ready(MultiValue::new())),
            NextAction::Suspend => {
                let (task_id, wait_id) = state.tasks.start_stream_next_wait(Arc::clone(&cell))?;
                lock(&cell.state)
                    .consumers
                    .push_back(ConsumerWaiter { task_id, wait_id });
                Ok(AwaitStart::Pending(wait_id))
            }
        }
    }

    /// Closes a stream and wakes every suspended waiter.
    pub(crate) fn close(&self, state: &Arc<SdkState>, handle: Value) -> Result<bool, LuaHostError> {
        let cell = stream_cell(state, handle)?;
        let (consumers, producers) = {
            let mut stream = lock(&cell.state);
            if stream.closed {
                return Ok(false);
            }
            stream.closed = true;
            (
                std::mem::take(&mut stream.consumers),
                std::mem::take(&mut stream.producers),
            )
        };
        let _removed = lock(&self.open).remove(&cell.id);
        for consumer in consumers {
            let _woken = state
                .tasks
                .wake_stream_next(consumer.task_id, consumer.wait_id, None);
        }
        for producer in producers {
            let _woken = state.tasks.wake_stream_push(
                producer.task_id,
                producer.wait_id,
                Err(stream_closed()),
            );
        }
        Ok(true)
    }

    /// Returns whether a stream handle is closed.
    pub(crate) fn is_closed(
        &self,
        state: &Arc<SdkState>,
        handle: Value,
    ) -> Result<bool, LuaHostError> {
        Ok(stream_cell(state, handle)?.is_closed())
    }

    /// Closes and removes every stream created at or after `mark`.
    pub(crate) fn rollback_from(&self, mark: u64) {
        let mut open = lock(&self.open);
        let removed = open
            .iter()
            .filter(|(id, _)| **id >= mark)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in removed {
            if let Some(cell) = open.remove(&id) {
                cell.close_for_shutdown();
            }
        }
    }

    /// Closes every stream when the realm terminates.
    pub(crate) fn shutdown(&self) {
        let mut open = lock(&self.open);
        for (_, cell) in std::mem::take(&mut *open) {
            cell.close_for_shutdown();
        }
    }
}

fn parse_capacity(options: Value, max_stream_items: usize) -> Result<usize, LuaHostError> {
    let default_capacity = DEFAULT_STREAM_CAPACITY.min(max_stream_items);
    let table = match options {
        Value::Nil => return Ok(default_capacity),
        Value::Table(table) => table,
        other => {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!(
                    "stream options must be a table or nil, got a Lua {}",
                    other.type_name()
                ),
            ))
        }
    };
    parse_capacity_table(&table, max_stream_items, default_capacity)
}

fn parse_capacity_table(
    table: &Table,
    max_stream_items: usize,
    default_capacity: usize,
) -> Result<usize, LuaHostError> {
    let mut capacity = None;
    for pair in table.clone().pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!("reading stream options failed: {error}"),
            )
        })?;
        let key = match key {
            Value::String(key) => key.to_str().map_err(|error| {
                LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!("a stream option key is not valid UTF-8: {error}"),
                )
            })?,
            other => {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!(
                        "stream option keys must be strings, got a Lua {}",
                        other.type_name()
                    ),
                ))
            }
        };
        if key != "capacity" {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!("unknown stream option `{key}`"),
            ));
        }
        let value = match value {
            Value::Integer(value) if value >= 1 => value,
            Value::Integer(_) => {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    "the stream capacity must be a positive integer",
                ))
            }
            other => {
                return Err(LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!(
                        "the stream capacity must be an integer, got a Lua {}",
                        other.type_name()
                    ),
                ))
            }
        };
        let value = usize::try_from(value).map_err(|_| {
            LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                "the stream capacity is outside the host range",
            )
        })?;
        if value > max_stream_items {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueLimitExceeded,
                format!(
                    "the stream capacity must not exceed the realm limit of {max_stream_items} items"
                ),
            ));
        }
        capacity = Some(value);
    }
    Ok(capacity.unwrap_or(default_capacity))
}

fn stream_cell(state: &Arc<SdkState>, value: Value) -> Result<Arc<StreamCell>, LuaHostError> {
    let userdata = match value {
        Value::UserData(userdata) => userdata,
        other => {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!(
                    "expected a freya.async stream handle, got a Lua {}",
                    other.type_name()
                ),
            ))
        }
    };
    let borrowed = userdata.borrow::<LuaStreamHandle>().map_err(|_| {
        LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            "expected a freya.async stream handle",
        )
    })?;
    if !Arc::ptr_eq(&borrowed.state, state) {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueInvalid,
            "the stream handle does not belong to this realm",
        ));
    }
    Ok(Arc::clone(&borrowed.cell))
}

fn ready_true() -> MultiValue {
    let mut values = MultiValue::new();
    values.push_back(Value::Boolean(true));
    values
}

fn stream_closed() -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::StreamClosed, "the stream is closed")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
