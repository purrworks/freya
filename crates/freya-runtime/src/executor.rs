//! The Tokio host executor that runs provider futures outside a Lua realm.
//!
//! A realm owner thread is a plain OS thread. Polling a `reqwest`/`hyper`
//! future there would run it without an ambient Tokio reactor, so the
//! dispatcher hands the future to this executor and waits for a oneshot result
//! on the realm thread instead. The executor's runtime lives on a dedicated
//! thread: its shutdown happens there, so dropping a [`Runtime`] from an async
//! context does not panic the way dropping a Tokio runtime inline would.
//!
//! Shutdown joins that thread, so it waits for the runtime to drop its spawned
//! tasks. A provider future that never yields and never completes cannot be
//! interrupted by shutdown; the host that installs such a provider owns the
//! deadline that bounds it.
//!
//! Dropping the last runtime owner from a task or provider future that the
//! executor itself runs cannot join the executor thread it is running on: the
//! drop records the executor identity on its own threads and detaches shutdown
//! instead, so the executor thread finishes teardown after the current task
//! yields. Dropping from any other thread keeps the synchronous join.
//!
//! [`Runtime`]: crate::Runtime

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;

use freya_lua_host::{LuaHostError, LuaHostErrorCode};
use tokio::sync::{mpsc, oneshot};

type HostTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Process-wide source of executor identities.
static NEXT_EXECUTOR_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Identity of the executor whose thread is running the current code.
    ///
    /// A zero value means the current thread does not belong to a host
    /// executor. The dedicated executor thread and every Tokio worker thread
    /// it starts record the same identity, so a drop from either path detects
    /// that joining the executor thread would wait on itself.
    static CURRENT_EXECUTOR: Cell<u64> = const { Cell::new(0) };
}

/// The process-wide Tokio runtime that serves every Lua realm of one runtime.
pub(crate) struct HostExecutor {
    tasks: Option<mpsc::UnboundedSender<HostTask>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    executor_id: u64,
    #[cfg(test)]
    finished: Arc<AtomicBool>,
}

impl HostExecutor {
    /// Starts the dedicated executor thread.
    ///
    /// A runtime that cannot be constructed leaves the task channel closed, so
    /// every later [`HostExecutor::spawn`] reports a structured host failure
    /// instead of silently running the future on the caller's thread.
    pub(crate) fn start() -> Self {
        let executor_id = NEXT_EXECUTOR_ID.fetch_add(1, Ordering::Relaxed);
        let (tasks, mut receiver) = mpsc::unbounded_channel::<HostTask>();
        #[cfg(test)]
        let finished = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let thread_finished = Arc::clone(&finished);
        let thread = std::thread::Builder::new()
            .name("freya-host-executor".to_owned())
            .spawn(move || {
                let _previous = CURRENT_EXECUTOR.with(|current| current.replace(executor_id));
                if let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .on_thread_start(move || {
                        let _previous =
                            CURRENT_EXECUTOR.with(|current| current.replace(executor_id));
                    })
                    .build()
                {
                    runtime.block_on(async {
                        while let Some(task) = receiver.recv().await {
                            runtime.spawn(task);
                        }
                    });
                }
                #[cfg(test)]
                thread_finished.store(true, Ordering::Release);
            })
            .ok();
        Self {
            tasks: Some(tasks),
            thread: Mutex::new(thread),
            executor_id,
            #[cfg(test)]
            finished,
        }
    }

    /// Returns the flag the executor thread sets when it has stopped.
    ///
    /// This exists so a lifecycle test can prove the dedicated thread ended
    /// without polling a join handle or sleeping.
    #[cfg(test)]
    pub(crate) fn finished(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.finished)
    }

    /// Schedules `future` on a host worker and returns its result receiver.
    ///
    /// The caller never polls the future itself. Dropping the receiver cancels
    /// nothing: the task finishes on the host runtime and its result is
    /// discarded, which keeps a cancelled realm wait from interrupting a
    /// provider call that is already in flight.
    pub(crate) fn spawn<F>(&self, future: F) -> Result<oneshot::Receiver<F::Output>, LuaHostError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let tasks = self.tasks.as_ref().ok_or_else(executor_unavailable)?;
        let (sender, receiver) = oneshot::channel();
        tasks
            .send(Box::pin(async move {
                let output = future.await;
                let _sent = sender.send(output);
            }))
            .map_err(|_| executor_unavailable())?;
        Ok(receiver)
    }
}

impl Drop for HostExecutor {
    fn drop(&mut self) {
        drop(self.tasks.take());
        let thread = lock(&self.thread).take();
        if let Some(thread) = thread {
            if CURRENT_EXECUTOR.with(|current| current.get()) == self.executor_id {
                // Dropping on the executor's own thread or one of its workers:
                // joining would wait on the current task. The task channel is
                // closed already, so the executor thread finishes shutdown
                // after the current task yields or returns.
                return;
            }
            // The runtime is dropped on its own thread after the task channel
            // closes, so this join waits for that shutdown rather than for a
            // provider call from the dropping thread.
            let _joined = thread.join();
        }
    }
}

fn executor_unavailable() -> LuaHostError {
    LuaHostError::new(
        LuaHostErrorCode::HostUnavailable,
        "the Tokio host executor is not available",
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
