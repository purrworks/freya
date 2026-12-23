//! Bounded transient per-run event streams and cursor subscriptions.
//!
//! Every active run owns one [`RunEventStream`]. Starting a run establishes
//! the stream with a `RunEventKind::State(RunState::Running)` event at
//! [`RunEventSequence::FIRST`]; the runtime appends lifecycle transitions such
//! as `Cancelling`, `Completed`, `Failed` and `Cancelled`, and the terminal
//! state is the final sequence assigned before the stream closes. Generic
//! output chunks and tool progress are published through
//! [`RuntimeHandle::emit_run_event`](crate::RuntimeHandle::emit_run_event).
//! Model calls made inside an active run also publish bounded transient
//! `StreamChunk` events with the closed
//! [`ModelStreamLabel`](crate::ModelStreamLabel) vocabulary on the same stream;
//! the final model response is still returned whole and no chunk is persisted.
//! Every event is transient live stream data and never a durable EventLog fact.
//!
//! Each stream retains at most
//! [`Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY`](crate::Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY)
//! events in a bounded ring. A [`RunEventSubscription`] holds only a cursor and
//! a watch receiver, so subscribers add no per-subscriber event queue: memory is
//! bounded per run and per subscriber regardless of how slowly a subscriber
//! reads. A subscriber whose cursor falls behind the retained ring receives an
//! explicit [`RunEventStreamOutcome::Lagged`] outcome and resumes at the oldest
//! retained event instead of blocking the publisher or growing memory. Healthy
//! subscribers observe every sequence in order.
//!
//! When a run reaches a terminal state, its closed stream is retained for a
//! bounded number of completed runs
//! ([`Runtime::DEFAULT_RETAINED_RUN_EVENT_STREAMS`](crate::Runtime::DEFAULT_RETAINED_RUN_EVENT_STREAMS))
//! so a subscription created just after completion can still replay the
//! retained events and observe the close. Older closed streams are evicted and
//! later subscription attempts reject with
//! [`RuntimeErrorCode::RunNotFound`](crate::RuntimeErrorCode::RunNotFound).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use freya_lua_host::{HostValue, ValueLimits};
use tokio::sync::watch;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::{AppInstanceId, RunId};
use crate::run_protocol::{
    RunEvent, RunEventKind, RunEventSequence, RunState, RunStreamChunk, RunToolProgress,
};

/// Default maximum number of transient events retained per run stream.
pub(crate) const DEFAULT_RUN_EVENT_HISTORY_CAPACITY: usize = 64;

/// Default maximum number of closed run streams retained for late subscriptions.
pub(crate) const DEFAULT_RETAINED_RUN_EVENT_STREAMS: usize = 16;

/// One observation from a [`RunEventSubscription`].
#[derive(Clone, Debug, PartialEq)]
pub enum RunEventStreamOutcome {
    /// The next retained event in per-run sequence order.
    Event(RunEvent),
    /// The subscriber fell behind the bounded history, so some transient
    /// sequences were dropped before they could be read.
    Lagged {
        /// How many sequence numbers between the subscriber's cursor and the
        /// oldest retained sequence were dropped.
        skipped: u64,
        /// The oldest sequence still retained; the next call to
        /// [`RunEventSubscription::next_event`] resumes here.
        resume_from: RunEventSequence,
    },
    /// The stream is closed and the subscriber has received every retained
    /// event available at its cursor. A terminal state event, when retained,
    /// is delivered as [`RunEventStreamOutcome::Event`] before this outcome.
    Closed,
}

/// A cursor-based subscriber to one run's bounded transient event stream.
///
/// A subscription delivers already-recorded events from the requested starting
/// sequence followed by live events, without missing or duplicating a sequence
/// while its cursor remains inside the bounded history. Multiple concurrent
/// subscribers read the same ordered stream independently.
///
/// A subscription owns only its cursor, a bounded history reference and a
/// wake receiver; it has no per-subscriber queue and registers no cleanup
/// callback. Dropping a pending [`RunEventSubscription::next_event`] future
/// before it resolves leaves the cursor unchanged, and dropping a subscription
/// leaks no state. Waiting parks on the stream wake signal without polling, and
/// yields the terminal state event followed by [`RunEventStreamOutcome::Closed`]
/// once the run finishes.
pub struct RunEventSubscription {
    stream: Arc<RunEventStream>,
    next_sequence: Option<RunEventSequence>,
    changed: watch::Receiver<u64>,
}

impl RunEventSubscription {
    /// Returns the run identity this subscription reads.
    pub fn run_id(&self) -> &RunId {
        self.stream.run_id()
    }

    /// Returns the next sequence the subscription expects to deliver, or
    /// `None` when it has consumed the maximum sequence.
    pub fn next_sequence(&self) -> Option<RunEventSequence> {
        self.next_sequence
    }

    /// Waits for the next retained event, explicit lag notice, or close.
    ///
    /// The future parks on the run stream's wake signal until an event is
    /// retained, the stream closes, or the subscriber becomes due for a lag
    /// notice. Dropping this future before it resolves is safe: the subscription
    /// keeps its cursor and a later call observes the same next outcome.
    pub async fn next_event(&mut self) -> RunEventStreamOutcome {
        loop {
            if let Some(outcome) = self.poll_next() {
                return outcome;
            }
            if self.changed.changed().await.is_err() {
                if let Some(outcome) = self.poll_next() {
                    return outcome;
                }
                return RunEventStreamOutcome::Closed;
            }
        }
    }

    fn poll_next(&mut self) -> Option<RunEventStreamOutcome> {
        let state = lock(&self.stream.state);
        let cursor = match self.next_sequence {
            Some(cursor) => cursor,
            None => return Some(RunEventStreamOutcome::Closed),
        };
        let (oldest, latest) = match (state.events.front(), state.events.back()) {
            (Some(oldest), Some(latest)) => (oldest.sequence(), latest.sequence()),
            _ => {
                return if state.closed {
                    Some(RunEventStreamOutcome::Closed)
                } else {
                    None
                };
            }
        };
        if cursor < oldest {
            let skipped = oldest.get() - cursor.get();
            self.next_sequence = Some(oldest);
            return Some(RunEventStreamOutcome::Lagged {
                skipped,
                resume_from: oldest,
            });
        }
        if cursor > latest {
            return if state.closed {
                Some(RunEventStreamOutcome::Closed)
            } else {
                None
            };
        }
        let event = state
            .events
            .iter()
            .find(|event| event.sequence() == cursor)
            .cloned();
        match event {
            Some(event) => {
                self.next_sequence = cursor.next();
                Some(RunEventStreamOutcome::Event(event))
            }
            None => Some(RunEventStreamOutcome::Closed),
        }
    }
}

impl std::fmt::Debug for RunEventSubscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunEventSubscription")
            .field("run_id", self.stream.run_id())
            .field("next_sequence", &self.next_sequence)
            .finish()
    }
}

pub(crate) struct RunEventStream {
    run_id: RunId,
    instance_id: AppInstanceId,
    state: Mutex<RunEventStreamState>,
    changed: watch::Sender<u64>,
}

struct RunEventStreamState {
    capacity: usize,
    events: VecDeque<RunEvent>,
    next_sequence: Option<RunEventSequence>,
    closed: bool,
}

impl RunEventStream {
    /// Creates a stream whose first event records the run entering `Running`.
    pub(crate) fn new(run_id: RunId, instance_id: AppInstanceId, capacity: usize) -> Self {
        let first = RunEvent::new(
            run_id.clone(),
            instance_id.clone(),
            RunEventSequence::FIRST,
            RunEventKind::State(RunState::Running),
        );
        let next_sequence = RunEventSequence::FIRST.next();
        let mut events = VecDeque::new();
        events.push_back(first);
        let (changed, _receiver) = watch::channel(0);
        Self {
            run_id,
            instance_id,
            state: Mutex::new(RunEventStreamState {
                capacity: capacity.max(1),
                events,
                next_sequence,
                closed: false,
            }),
            changed,
        }
    }

    pub(crate) fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Appends one generic event while the stream is open.
    pub(crate) fn publish(&self, kind: RunEventKind) -> Result<RunEvent, RuntimeError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(event_stream_closed());
        }
        let event = self.append(&mut state, kind)?;
        self.notify_changed();
        Ok(event)
    }

    /// Appends a runtime-owned lifecycle state while the stream is open.
    pub(crate) fn publish_state(&self, state: RunState) -> Result<RunEvent, RuntimeError> {
        self.publish(RunEventKind::State(state))
    }

    /// Appends the final terminal state event and closes the stream.
    ///
    /// The stream is marked closed even if the terminal append cannot allocate
    /// a sequence, so waiters still wake and observe the close.
    pub(crate) fn close_with_terminal(&self, terminal: RunState) -> Result<RunEvent, RuntimeError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(event_stream_closed());
        }
        let result = self.append(&mut state, RunEventKind::State(terminal));
        state.closed = true;
        self.notify_changed();
        result
    }

    pub(crate) fn subscribe(self: &Arc<Self>, since: RunEventSequence) -> RunEventSubscription {
        RunEventSubscription {
            stream: Arc::clone(self),
            next_sequence: Some(since),
            changed: self.changed.subscribe(),
        }
    }

    fn append(
        &self,
        state: &mut RunEventStreamState,
        kind: RunEventKind,
    ) -> Result<RunEvent, RuntimeError> {
        let sequence = state.next_sequence.ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::EventFailed,
                "the per-run event sequence space is exhausted",
            )
        })?;
        let event = RunEvent::new(
            self.run_id.clone(),
            self.instance_id.clone(),
            sequence,
            kind,
        );
        state.next_sequence = sequence.next();
        if state.events.len() >= state.capacity {
            let _dropped = state.events.pop_front();
        }
        state.events.push_back(event.clone());
        Ok(event)
    }

    fn notify_changed(&self) {
        self.changed
            .send_modify(|version| *version = version.wrapping_add(1));
    }
}

/// Bounded retention of closed run streams for subscriptions created after a
/// run reached its terminal state.
pub(crate) struct ClosedRunEventStreams {
    capacity: usize,
    order: VecDeque<RunId>,
    streams: BTreeMap<RunId, Arc<RunEventStream>>,
}

impl ClosedRunEventStreams {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            order: VecDeque::new(),
            streams: BTreeMap::new(),
        }
    }

    /// Retains one closed stream, evicting the oldest retained stream when the
    /// bound is exceeded.
    pub(crate) fn retain(&mut self, stream: Arc<RunEventStream>) {
        if self.capacity == 0 {
            return;
        }
        let run_id = stream.run_id().clone();
        if self.streams.contains_key(&run_id) {
            return;
        }
        let _previous = self.streams.insert(run_id.clone(), stream);
        self.order.push_back(run_id);
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                let _removed = self.streams.remove(&oldest);
            }
        }
    }

    pub(crate) fn get(&self, run: &RunId) -> Option<Arc<RunEventStream>> {
        self.streams.get(run).cloned()
    }

    pub(crate) fn contains(&self, run: &RunId) -> bool {
        self.streams.contains_key(run)
    }
}

/// Validates a public run event against label bounds and runtime value limits.
///
/// Lifecycle state events are runtime-owned, so a public emit cannot inject or
/// forge a state transition. Chunk and tool progress payloads are validated
/// against `limits`; an invalid event is rejected without consuming a sequence.
pub(crate) fn validate_public_run_event(
    kind: &RunEventKind,
    limits: &ValueLimits,
) -> Result<(), RuntimeError> {
    match kind {
        RunEventKind::State(_) => Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            "run state events are emitted by the runtime lifecycle only",
        )),
        RunEventKind::StreamChunk(chunk) => {
            validate_label(
                "run stream label",
                chunk.stream(),
                RunStreamChunk::MAX_STREAM_LABEL_BYTES,
            )?;
            validate_event_value("run stream payload", chunk.payload(), limits)
        }
        RunEventKind::ToolProgress(progress) => {
            validate_label(
                "run tool name",
                progress.tool(),
                RunToolProgress::MAX_TOOL_NAME_BYTES,
            )?;
            validate_event_value("run tool progress payload", progress.payload(), limits)
        }
    }
}

fn validate_label(kind: &str, value: &str, max_bytes: usize) -> Result<(), RuntimeError> {
    if value.is_empty() || value.len() > max_bytes {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} must be 1 to {max_bytes} UTF-8 bytes"),
        ));
    }
    Ok(())
}

fn validate_event_value(
    kind: &str,
    value: &HostValue,
    limits: &ValueLimits,
) -> Result<(), RuntimeError> {
    let mut stack = vec![(value, 0usize)];
    while let Some((value, depth)) = stack.pop() {
        match value {
            HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => {}
            HostValue::Float(number) => {
                if !number.is_finite() {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InvalidArgument,
                        format!("an {kind} number must be finite"),
                    ));
                }
            }
            HostValue::String(text) => {
                if text.len() > limits.max_string_bytes {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InvalidArgument,
                        format!(
                            "an {kind} string exceeded {} bytes",
                            limits.max_string_bytes
                        ),
                    ));
                }
            }
            HostValue::Array(values) => {
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InvalidArgument,
                        format!("{kind} nesting exceeded {} levels", limits.max_depth),
                    ));
                }
                if values.len() > limits.max_items {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InvalidArgument,
                        format!("an {kind} array exceeded {} entries", limits.max_items),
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
                        RuntimeErrorCode::InvalidArgument,
                        format!("{kind} nesting exceeded {} levels", limits.max_depth),
                    ));
                }
                if values.len() > limits.max_items {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::InvalidArgument,
                        format!("an {kind} map exceeded {} entries", limits.max_items),
                    ));
                }
                for (key, child) in values {
                    if key.len() > limits.max_string_bytes {
                        return Err(RuntimeError::new(
                            RuntimeErrorCode::InvalidArgument,
                            format!(
                                "an {kind} map key exceeded {} bytes",
                                limits.max_string_bytes
                            ),
                        ));
                    }
                    stack.push((child, child_depth));
                }
            }
        }
    }
    value.validate(limits).map_err(|error| {
        RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("{kind} payload exceeded value limits: {}", error.message()),
        )
    })?;
    Ok(())
}

fn event_stream_closed() -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorCode::EventFailed,
        "the run event stream is closed",
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    use freya_kernel::KernelName;

    use super::*;
    use crate::run_protocol::RunProtocolVersion;

    struct CountingWaker {
        count: AtomicUsize,
    }

    impl CountingWaker {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                count: AtomicUsize::new(0),
            })
        }

        fn waker(self: &Arc<Self>) -> Waker {
            Waker::from(Arc::clone(self))
        }

        fn count(&self) -> usize {
            self.count.load(Ordering::Relaxed)
        }
    }

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            let _previous = self.count.fetch_add(1, Ordering::Relaxed);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let _previous = self.count.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn test_run(sequence: u64) -> RunId {
        RunId::from_name(KernelName::from_string(format!(
            "freya.run.events.{sequence}"
        )))
    }

    fn test_instance(sequence: u64) -> AppInstanceId {
        AppInstanceId::from_name(KernelName::from_string(format!(
            "freya.instance.events.{sequence}"
        )))
    }

    fn chunk(stream: &str, text: &str) -> RunEventKind {
        match RunStreamChunk::new(stream, HostValue::String(text.to_owned())) {
            Ok(chunk) => RunEventKind::StreamChunk(chunk),
            Err(error) => panic!("the test stream chunk must be valid: {error}"),
        }
    }

    fn progress(tool: &str, text: &str) -> RunEventKind {
        match RunToolProgress::new(tool, HostValue::String(text.to_owned())) {
            Ok(progress) => RunEventKind::ToolProgress(progress),
            Err(error) => panic!("the test tool progress must be valid: {error}"),
        }
    }

    fn expect_ok<T>(result: Result<T, RuntimeError>, label: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{label}: {error}"),
        }
    }

    fn next_sequence(sequence: RunEventSequence) -> RunEventSequence {
        match sequence.next() {
            Some(next) => next,
            None => panic!("the test sequence space was unexpectedly exhausted"),
        }
    }

    fn poll_once<F: Future>(future: &mut std::pin::Pin<Box<F>>, waker: &Waker) -> Poll<F::Output> {
        let mut context = Context::from_waker(waker);
        future.as_mut().poll(&mut context)
    }

    fn expect_event(outcome: RunEventStreamOutcome, label: &str) -> RunEvent {
        match outcome {
            RunEventStreamOutcome::Event(event) => event,
            other => panic!("{label}: expected an event, got {other:?}"),
        }
    }

    fn expect_lagged(outcome: RunEventStreamOutcome, label: &str) -> (u64, RunEventSequence) {
        match outcome {
            RunEventStreamOutcome::Lagged {
                skipped,
                resume_from,
            } => (skipped, resume_from),
            other => panic!("{label}: expected a lag notice, got {other:?}"),
        }
    }

    fn expect_closed(outcome: RunEventStreamOutcome, label: &str) {
        match outcome {
            RunEventStreamOutcome::Closed => {}
            other => panic!("{label}: expected a closed stream, got {other:?}"),
        }
    }

    #[test]
    fn starting_a_stream_records_running_first_and_assigns_contiguous_sequences() {
        let run = test_run(1);
        let instance = test_instance(1);
        let stream = Arc::new(RunEventStream::new(run.clone(), instance.clone(), 4));
        let mut subscription = stream.subscribe(RunEventSequence::FIRST);
        assert_eq!(subscription.run_id(), &run);
        assert_eq!(subscription.next_sequence(), Some(RunEventSequence::FIRST));

        let first = match stream.subscribe(RunEventSequence::FIRST).poll_next() {
            Some(outcome) => expect_event(outcome, "running event"),
            None => panic!("the running event must replay immediately"),
        };
        assert_eq!(first.protocol_version(), RunProtocolVersion::V1);
        assert_eq!(first.run_id(), &run);
        assert_eq!(first.instance_id(), &instance);
        assert_eq!(first.sequence(), RunEventSequence::FIRST);
        assert_eq!(first.kind(), &RunEventKind::State(RunState::Running));

        let second = expect_ok(stream.publish(chunk("output", "a")), "first chunk");
        assert_eq!(second.sequence(), next_sequence(RunEventSequence::FIRST));
        let third = expect_ok(stream.publish(progress("search", "b")), "progress");
        assert_eq!(third.sequence(), next_sequence(second.sequence()));
        assert_eq!(
            third.kind().as_str(),
            "tool_progress",
            "the stream transports generic payload kinds unchanged"
        );

        let mut outcomes = Vec::new();
        for _ in 0..3 {
            let outcome = poll_once(
                &mut Box::pin(subscription.next_event()),
                &CountingWaker::new().waker(),
            );
            match outcome {
                Poll::Ready(outcome) => outcomes.push(outcome),
                Poll::Pending => panic!("a retained event must be ready immediately"),
            }
        }
        let sequences: Vec<u64> = outcomes
            .iter()
            .map(|outcome| match outcome {
                RunEventStreamOutcome::Event(event) => event.sequence().get(),
                other => panic!("expected an event, got {other:?}"),
            })
            .collect();
        assert_eq!(sequences, vec![1, 2, 3]);
    }

    #[test]
    fn subscribers_replay_from_their_cursor_and_follow_live_events_without_duplicates() {
        let stream = Arc::new(RunEventStream::new(test_run(2), test_instance(2), 8));
        let mut early = stream.subscribe(RunEventSequence::FIRST);
        let first = match early.poll_next() {
            Some(outcome) => expect_event(outcome, "early running event"),
            None => panic!("the running event must be ready immediately"),
        };
        let second = expect_ok(stream.publish(chunk("output", "one")), "first chunk");
        let third = expect_ok(stream.publish(chunk("output", "two")), "second chunk");
        assert_eq!(first.sequence(), RunEventSequence::FIRST);
        assert_eq!(second.sequence(), next_sequence(first.sequence()));
        assert_eq!(third.sequence(), next_sequence(second.sequence()));
        for expected in [second.sequence(), third.sequence()] {
            let event = match early.poll_next() {
                Some(outcome) => expect_event(outcome, "early live event"),
                None => panic!("the early subscriber must observe live events"),
            };
            assert_eq!(event.sequence(), expected);
        }

        let mut replay = stream.subscribe(RunEventSequence::FIRST);
        for expected in [first.sequence(), second.sequence(), third.sequence()] {
            let outcome = replay.poll_next();
            let event = match outcome {
                Some(outcome) => expect_event(outcome, "replayed event"),
                None => panic!("recorded events must replay immediately"),
            };
            assert_eq!(event.sequence(), expected);
        }

        let mut resume = stream.subscribe(next_sequence(second.sequence()));
        let resumed = match resume.poll_next() {
            Some(outcome) => expect_event(outcome, "resumed event"),
            None => panic!("a recorded cursor must replay immediately"),
        };
        assert_eq!(resumed.sequence(), third.sequence());

        let fourth = expect_ok(stream.publish(chunk("output", "three")), "third chunk");
        for (label, subscription) in [
            ("early", &mut early),
            ("replay", &mut replay),
            ("resume", &mut resume),
        ] {
            let event = match subscription.poll_next() {
                Some(outcome) => expect_event(outcome, label),
                None => panic!("{label}: live event must be ready"),
            };
            assert_eq!(event.sequence(), fourth.sequence(), "{label}");
            assert_eq!(event.kind(), fourth.kind(), "{label}");
        }
    }

    #[test]
    fn a_slow_subscriber_reports_lag_while_a_healthy_subscriber_keeps_order() {
        let stream = Arc::new(RunEventStream::new(test_run(3), test_instance(3), 3));
        let mut slow = stream.subscribe(RunEventSequence::FIRST);
        let mut healthy = stream.subscribe(RunEventSequence::FIRST);
        let running = match healthy.poll_next() {
            Some(outcome) => expect_event(outcome, "healthy running event"),
            None => panic!("the running event must be ready immediately"),
        };
        assert_eq!(running.sequence(), RunEventSequence::FIRST);

        let mut published = Vec::new();
        for index in 0..4 {
            let event = expect_ok(
                stream.publish(chunk("output", &format!("chunk-{index}"))),
                "published chunk",
            );
            let observed = match healthy.poll_next() {
                Some(outcome) => expect_event(outcome, "healthy chunk"),
                None => panic!("healthy subscriber must observe each live chunk"),
            };
            assert_eq!(observed, event);
            published.push(event);
        }
        assert_eq!(
            published
                .iter()
                .map(|event| event.sequence().get())
                .collect::<Vec<_>>(),
            vec![2, 3, 4, 5],
            "healthy subscribers keep contiguous sequence order"
        );

        let lagged = match slow.poll_next() {
            Some(outcome) => expect_lagged(outcome, "slow subscriber lag"),
            None => panic!("a lagging subscriber must not wait on retained history"),
        };
        assert_eq!(lagged.0, 2, "sequences one and two were dropped");
        assert_eq!(
            lagged.1.get(),
            3,
            "retained history starts at sequence three"
        );

        let mut resumed_sequences = Vec::new();
        for _ in 0..3 {
            let event = match slow.poll_next() {
                Some(outcome) => expect_event(outcome, "slow resumed event"),
                None => panic!("retained events must be immediately readable"),
            };
            resumed_sequences.push(event.sequence().get());
        }
        assert_eq!(resumed_sequences, vec![3, 4, 5]);
        assert!(
            slow.poll_next().is_none(),
            "slow subscriber is now caught up"
        );

        let terminal = expect_ok(
            stream.close_with_terminal(RunState::Completed),
            "terminal event",
        );
        assert_eq!(terminal.sequence().get(), 6);
        for subscription in [&mut slow, &mut healthy] {
            let event = match subscription.poll_next() {
                Some(outcome) => expect_event(outcome, "terminal event"),
                None => panic!("terminal event must be delivered"),
            };
            assert_eq!(event, terminal);
            expect_closed(
                match subscription.poll_next() {
                    Some(outcome) => outcome,
                    None => panic!("a closed stream must report Closed"),
                },
                "closed stream",
            );
        }
    }

    #[test]
    fn closed_streams_replay_retained_history_then_close_and_report_lag() {
        let stream = Arc::new(RunEventStream::new(test_run(4), test_instance(4), 3));
        for index in 0..4 {
            let _event = expect_ok(
                stream.publish(chunk("output", &format!("chunk-{index}"))),
                "published chunk",
            );
        }
        let terminal = expect_ok(
            stream.close_with_terminal(RunState::Failed),
            "terminal event",
        );
        assert_eq!(terminal.sequence().get(), 6);
        assert!(matches!(
            stream.publish(chunk("output", "late")),
            Err(error) if error.code() == RuntimeErrorCode::EventFailed
        ));

        let mut from_start = stream.subscribe(RunEventSequence::FIRST);
        let (skipped, resume_from) = match from_start.poll_next() {
            Some(outcome) => expect_lagged(outcome, "closed stream lag"),
            None => panic!("closed stream must report lag immediately"),
        };
        assert_eq!(skipped, 3, "sequences one through three were overwritten");
        assert_eq!(resume_from.get(), 4);
        let mut sequences = Vec::new();
        loop {
            match from_start.poll_next() {
                Some(RunEventStreamOutcome::Event(event)) => {
                    sequences.push(event.sequence().get());
                }
                Some(RunEventStreamOutcome::Closed) => break,
                Some(other) => panic!("unexpected outcome after lag: {other:?}"),
                None => panic!("closed stream must never wait"),
            }
        }
        assert_eq!(sequences, vec![4, 5, 6]);

        let mut terminal_only = stream.subscribe(terminal.sequence());
        let event = match terminal_only.poll_next() {
            Some(outcome) => expect_event(outcome, "terminal replay"),
            None => panic!("terminal event must replay immediately"),
        };
        assert_eq!(event.sequence(), terminal.sequence());
        assert_eq!(event.kind(), &RunEventKind::State(RunState::Failed));
        expect_closed(
            match terminal_only.poll_next() {
                Some(outcome) => outcome,
                None => panic!("closed stream must report Closed"),
            },
            "after terminal replay",
        );

        let mut ahead = stream.subscribe(next_sequence(terminal.sequence()));
        expect_closed(
            match ahead.poll_next() {
                Some(outcome) => outcome,
                None => panic!("a cursor past the terminal must report Closed"),
            },
            "cursor ahead of closed stream",
        );
    }

    #[test]
    fn waiting_parks_without_polling_and_wakes_for_live_events_and_close() {
        let stream = Arc::new(RunEventStream::new(test_run(5), test_instance(5), 4));
        let mut subscription = stream.subscribe(RunEventSequence::FIRST);
        let running = match subscription.poll_next() {
            Some(outcome) => expect_event(outcome, "running event"),
            None => panic!("the running event must be ready immediately"),
        };
        assert_eq!(running.sequence(), RunEventSequence::FIRST);

        let waker = CountingWaker::new();
        let waking = waker.waker();
        let mut pending = Box::pin(subscription.next_event());
        match poll_once(&mut pending, &waking) {
            Poll::Pending => {}
            Poll::Ready(outcome) => panic!("expected a parked wait, got {outcome:?}"),
        }
        assert_eq!(waker.count(), 0, "parking must not poll or wake itself");

        let published = expect_ok(stream.publish(chunk("output", "live")), "live chunk");
        assert!(
            waker.count() > 0,
            "publishing must wake a parked subscriber without polling"
        );
        let outcome = match poll_once(&mut pending, &waking) {
            Poll::Ready(outcome) => outcome,
            Poll::Pending => panic!("the woken wait must observe the published event"),
        };
        assert_eq!(expect_event(outcome, "woken event"), published);
        drop(pending);

        let waker = CountingWaker::new();
        let waking = waker.waker();
        let mut pending = Box::pin(subscription.next_event());
        match poll_once(&mut pending, &waking) {
            Poll::Pending => {}
            Poll::Ready(outcome) => panic!("expected a parked wait, got {outcome:?}"),
        }
        let terminal = expect_ok(
            stream.close_with_terminal(RunState::Cancelled),
            "terminal event",
        );
        assert!(
            waker.count() > 0,
            "closing the stream must wake a parked subscriber"
        );
        let outcome = match poll_once(&mut pending, &waking) {
            Poll::Ready(outcome) => outcome,
            Poll::Pending => panic!("the woken wait must observe the terminal event"),
        };
        assert_eq!(expect_event(outcome, "terminal wake"), terminal);
        drop(pending);
        expect_closed(
            match subscription.poll_next() {
                Some(outcome) => outcome,
                None => panic!("closed stream must report Closed"),
            },
            "close after terminal",
        );
    }

    #[test]
    fn dropping_a_pending_wait_or_subscription_is_cancellation_safe_and_leaks_nothing() {
        let stream = Arc::new(RunEventStream::new(test_run(6), test_instance(6), 4));
        let mut subscription = stream.subscribe(RunEventSequence::FIRST);
        let running = match subscription.poll_next() {
            Some(outcome) => expect_event(outcome, "running event"),
            None => panic!("the running event must be ready immediately"),
        };
        assert_eq!(running.sequence(), RunEventSequence::FIRST);

        let waker = CountingWaker::new().waker();
        let mut pending = Box::pin(subscription.next_event());
        match poll_once(&mut pending, &waker) {
            Poll::Pending => {}
            Poll::Ready(outcome) => panic!("expected a parked wait, got {outcome:?}"),
        }
        drop(pending);

        let published = expect_ok(stream.publish(chunk("output", "after drop")), "chunk");
        let outcome = match subscription.poll_next() {
            Some(outcome) => expect_event(outcome, "event after dropped wait"),
            None => panic!("the published event must not be lost after dropping a wait"),
        };
        assert_eq!(outcome, published);
        assert_eq!(subscription.next_sequence(), published.sequence().next());

        assert_eq!(
            Arc::strong_count(&stream),
            2,
            "subscription holds one reference"
        );
        drop(subscription);
        assert_eq!(
            Arc::strong_count(&stream),
            1,
            "dropping a subscription must not retain any stream or waiter state"
        );

        let kept = stream.subscribe(RunEventSequence::FIRST);
        assert_eq!(Arc::strong_count(&stream), 2);
        drop(kept);
        assert_eq!(Arc::strong_count(&stream), 1);
    }

    #[test]
    fn closed_stream_retention_is_bounded_and_drops_evicted_entries_when_unreferenced() {
        let mut archive = ClosedRunEventStreams::new(2);
        let first = Arc::new(RunEventStream::new(test_run(10), test_instance(10), 2));
        let second = Arc::new(RunEventStream::new(test_run(11), test_instance(11), 2));
        let third = Arc::new(RunEventStream::new(test_run(12), test_instance(12), 2));
        let first_id = first.run_id().clone();
        let second_id = second.run_id().clone();
        let third_id = third.run_id().clone();
        let second_subscription = second.subscribe(RunEventSequence::FIRST);
        archive.retain(first);
        archive.retain(Arc::clone(&second));
        assert!(archive.contains(&first_id));
        assert!(archive.contains(&second_id));
        archive.retain(third);
        assert!(!archive.contains(&first_id));
        assert!(archive.contains(&second_id));
        assert!(archive.contains(&third_id));
        assert!(archive.get(&first_id).is_none());
        assert_eq!(
            Arc::strong_count(&second),
            3,
            "the archive, test reference and subscriber each hold the retained stream"
        );
        drop(second_subscription);
        assert_eq!(Arc::strong_count(&second), 2);
        drop(second);
        assert_eq!(
            archive.streams.get(&second_id).map(Arc::strong_count),
            Some(1),
            "retained streams drop once external references end"
        );
    }

    #[test]
    fn exhausted_sequences_close_the_subscription_and_reject_further_events() {
        let stream = Arc::new(RunEventStream::new(test_run(7), test_instance(7), 4));
        let last = match RunEventSequence::new(u64::MAX) {
            Some(sequence) => sequence,
            None => panic!("the maximum sequence must be valid"),
        };
        {
            let mut state = lock(&stream.state);
            state.next_sequence = Some(last);
        }
        let mut subscription = stream.subscribe(last);
        let event = expect_ok(
            stream.publish(chunk("output", "final")),
            "max sequence event",
        );
        assert_eq!(event.sequence(), last);
        let observed = match subscription.poll_next() {
            Some(outcome) => expect_event(outcome, "max sequence event"),
            None => panic!("the maximum sequence event must be delivered"),
        };
        assert_eq!(observed, event);
        assert_eq!(subscription.next_sequence(), None);
        expect_closed(
            match subscription.poll_next() {
                Some(outcome) => outcome,
                None => panic!("an exhausted sequence space must report Closed"),
            },
            "exhausted sequence space",
        );
        let error = match stream.publish(chunk("output", "after max")) {
            Ok(_) => panic!("an exhausted sequence space must reject publication"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::EventFailed);
    }

    #[test]
    fn public_run_event_validation_rejects_lifecycle_states_and_oversized_payloads() {
        let limits = ValueLimits::new(2, 2, 8);
        let state_error =
            match validate_public_run_event(&RunEventKind::State(RunState::Completed), &limits) {
                Ok(()) => panic!("public state events must be rejected"),
                Err(error) => error,
            };
        assert_eq!(state_error.code(), RuntimeErrorCode::InvalidArgument);

        let valid = chunk("answer", "ok");
        assert_eq!(validate_public_run_event(&valid, &limits), Ok(()));
        assert_eq!(
            validate_public_run_event(&progress("search", "ok"), &limits),
            Ok(())
        );

        let deep = HostValue::Array(vec![HostValue::Array(vec![HostValue::Array(vec![
            HostValue::Null,
        ])])]);
        let invalid_kinds = [
            chunk("answer", "123456789"),
            RunEventKind::ToolProgress(
                match RunToolProgress::new(
                    "search",
                    HostValue::map([("123456789".to_owned(), HostValue::Null)]),
                ) {
                    Ok(progress) => progress,
                    Err(error) => panic!("the test progress must build: {error}"),
                },
            ),
            RunEventKind::StreamChunk(
                match RunStreamChunk::new("answer", HostValue::Array(vec![HostValue::Null; 3])) {
                    Ok(chunk) => chunk,
                    Err(error) => panic!("the test chunk must build: {error}"),
                },
            ),
            RunEventKind::ToolProgress(match RunToolProgress::new("search", deep) {
                Ok(progress) => progress,
                Err(error) => panic!("the test progress must build: {error}"),
            }),
            RunEventKind::StreamChunk(
                match RunStreamChunk::new("answer", HostValue::Float(f64::NAN)) {
                    Ok(chunk) => chunk,
                    Err(error) => panic!("the test chunk must build: {error}"),
                },
            ),
        ];
        for kind in invalid_kinds {
            let error = match validate_public_run_event(&kind, &limits) {
                Ok(()) => panic!("expected payload rejection for {kind:?}"),
                Err(error) => error,
            };
            assert_eq!(error.code(), RuntimeErrorCode::InvalidArgument);
        }

        let total_values = ValueLimits {
            max_total_values: 2,
            ..ValueLimits::default()
        };
        let value_error = match validate_public_run_event(
            &RunEventKind::StreamChunk(
                match RunStreamChunk::new(
                    "answer",
                    HostValue::array([HostValue::Null, HostValue::Null]),
                ) {
                    Ok(chunk) => chunk,
                    Err(error) => panic!("the test chunk must build: {error}"),
                },
            ),
            &total_values,
        ) {
            Ok(()) => panic!("stream payload exceeding total values must be rejected"),
            Err(error) => error,
        };
        assert_eq!(value_error.code(), RuntimeErrorCode::InvalidArgument);
        let total_bytes = ValueLimits {
            max_total_string_bytes: 2,
            ..ValueLimits::default()
        };
        let bytes_error = match validate_public_run_event(
            &RunEventKind::StreamChunk(
                match RunStreamChunk::new("answer", HostValue::String("abc".to_owned())) {
                    Ok(chunk) => chunk,
                    Err(error) => panic!("the test chunk must build: {error}"),
                },
            ),
            &total_bytes,
        ) {
            Ok(()) => panic!("stream payload exceeding total string bytes must be rejected"),
            Err(error) => error,
        };
        assert_eq!(bytes_error.code(), RuntimeErrorCode::InvalidArgument);
    }
}
