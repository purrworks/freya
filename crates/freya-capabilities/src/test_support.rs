//! Deterministic async helpers shared by this crate's unit tests.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

/// A thread-parking `block_on` that wakes on the polled future's waker.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = Box::pin(future);
    loop {
        let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// A deterministic [`ProviderTimer`](crate::ProviderTimer) whose deadlines
/// resolve only when a test fires them.
pub struct ManualTimer {
    state: Arc<ManualTimerState>,
}

impl ManualTimer {
    /// Creates a timer with no pending sleeps.
    pub fn new() -> Self {
        Self {
            state: Arc::new(ManualTimerState {
                sleeps: Mutex::new(Vec::new()),
                durations: Mutex::new(Vec::new()),
                next_id: AtomicU64::new(1),
            }),
        }
    }

    /// Resolves every sleep currently registered with the timer.
    pub fn fire_all(&self) {
        let entries = {
            let mut sleeps = lock(&self.state.sleeps);
            std::mem::take(&mut *sleeps)
        };
        for entry in entries {
            if let Some(waker) = entry.waker {
                waker.wake();
            }
        }
    }

    /// Returns the durations requested through the timer, in call order.
    pub fn durations(&self) -> Vec<Duration> {
        lock(&self.state.durations).clone()
    }
}

impl crate::ProviderTimer for ManualTimer {
    fn sleep(&self, duration: Duration) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
        let id = self.state.next_id.fetch_add(1, Ordering::Relaxed);
        lock(&self.state.durations).push(duration);
        lock(&self.state.sleeps).push(ManualSleepEntry { id, waker: None });
        Box::pin(ManualSleep {
            state: Arc::clone(&self.state),
            id,
        })
    }
}

struct ManualTimerState {
    sleeps: Mutex<Vec<ManualSleepEntry>>,
    durations: Mutex<Vec<Duration>>,
    next_id: AtomicU64,
}

struct ManualSleepEntry {
    id: u64,
    waker: Option<Waker>,
}

struct ManualSleep {
    state: Arc<ManualTimerState>,
    id: u64,
}

impl Future for ManualSleep {
    type Output = ();

    fn poll(self: std::pin::Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut sleeps = lock(&self.state.sleeps);
        match sleeps.iter_mut().find(|entry| entry.id == self.id) {
            Some(entry) => {
                entry.waker = Some(context.waker().clone());
                Poll::Pending
            }
            None => Poll::Ready(()),
        }
    }
}

impl Drop for ManualSleep {
    fn drop(&mut self) {
        lock(&self.state.sleeps).retain(|entry| entry.id != self.id);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
