//! Bounded per-run FIFO queue for cooperative steer input.
//!
//! Each active run owns one [`RunInputQueue`]. The queue accepts bounded
//! [`HostValue`] input up to a fixed capacity and assigns each accepted input
//! the next per-run [`RunInputSequence`] starting at
//! [`RunInputSequence::FIRST`]. A full queue rejects immediately with
//! [`RuntimeErrorCode::RunInputRejected`] instead of blocking or applying
//! backpressure to the caller. Cancellation and terminal cleanup clear pending
//! inputs so queued input is never delivered to Lua after the run stops
//! accepting it.

use std::collections::VecDeque;

use freya_lua_host::{HostValue, ValueLimits};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::identity::RunId;
use crate::run_protocol::{RunInput, RunInputSequence};

/// Default maximum number of pending steer inputs held per active run.
pub(crate) const DEFAULT_RUN_INPUT_CAPACITY: usize = 32;

/// One bounded FIFO steer input queue belonging to one active run.
pub(crate) struct RunInputQueue {
    capacity: usize,
    next_sequence: Option<RunInputSequence>,
    pending: VecDeque<PendingRunInput>,
}

struct PendingRunInput {
    sequence: RunInputSequence,
    input: HostValue,
}

impl RunInputQueue {
    /// Creates an empty queue with a fixed non-zero capacity.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            next_sequence: Some(RunInputSequence::FIRST),
            pending: VecDeque::new(),
        }
    }

    /// Validates and appends one input, assigning the next per-run sequence.
    ///
    /// A full queue, an exhausted sequence space or a value outside
    /// `limits` is rejected without consuming a sequence or blocking.
    pub(crate) fn push(
        &mut self,
        input: HostValue,
        limits: &ValueLimits,
    ) -> Result<RunInputSequence, RuntimeError> {
        if self.pending.len() >= self.capacity {
            return Err(run_input_rejected(format!(
                "the run input queue is full at its capacity of {}",
                self.capacity
            )));
        }
        let sequence = self
            .next_sequence
            .ok_or_else(|| run_input_rejected("the per-run input sequence space is exhausted"))?;
        validate_run_input(&input, limits)?;
        self.next_sequence = sequence.next();
        self.pending.push_back(PendingRunInput { sequence, input });
        Ok(sequence)
    }

    /// Removes and returns the oldest queued input for `run`.
    pub(crate) fn pop_front(&mut self, run: &RunId) -> Option<RunInput> {
        self.pending
            .pop_front()
            .map(|pending| RunInput::new(run.clone(), pending.sequence, pending.input))
    }

    /// Reverts the most recent [`RunInputQueue::push`], restoring the
    /// sequence the next accepted input will receive.
    ///
    /// The runtime calls this while holding the runs lock when persisting the
    /// accepted steer input to the durable event log fails, so a rejected
    /// steer leaves no consumable input behind and consumes no sequence.
    pub(crate) fn rollback_last(&mut self) -> bool {
        match self.pending.pop_back() {
            Some(pending) => {
                self.next_sequence = Some(pending.sequence);
                true
            }
            None => false,
        }
    }

    /// Drops every pending input while preserving the assigned sequence state.
    ///
    /// Cancellation clears queued inputs so a cancelled run never delivers
    /// input that was accepted before cancellation.
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }

    /// Returns how many inputs are pending; used by lifecycle tests.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.pending.len()
    }
}

pub(crate) fn run_input_rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::RunInputRejected, message)
}

/// Validates one steer input against the runtime value limits without
/// recursing on the caller's stack.
fn validate_run_input(input: &HostValue, limits: &ValueLimits) -> Result<(), RuntimeError> {
    let mut stack = vec![(input, 0usize)];
    while let Some((value, depth)) = stack.pop() {
        match value {
            HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => {}
            HostValue::Float(number) => {
                if !number.is_finite() {
                    return Err(run_input_rejected("a run input number must be finite"));
                }
            }
            HostValue::String(text) => {
                if text.len() > limits.max_string_bytes {
                    return Err(run_input_rejected(format!(
                        "a run input string exceeded {} bytes",
                        limits.max_string_bytes
                    )));
                }
            }
            HostValue::Array(values) => {
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(run_input_rejected(format!(
                        "run input nesting exceeded {} levels",
                        limits.max_depth
                    )));
                }
                if values.len() > limits.max_items {
                    return Err(run_input_rejected(format!(
                        "a run input array exceeded {} entries",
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
                    return Err(run_input_rejected(format!(
                        "run input nesting exceeded {} levels",
                        limits.max_depth
                    )));
                }
                if values.len() > limits.max_items {
                    return Err(run_input_rejected(format!(
                        "a run input map exceeded {} entries",
                        limits.max_items
                    )));
                }
                for (key, child) in values {
                    if key.len() > limits.max_string_bytes {
                        return Err(run_input_rejected(format!(
                            "a run input map key exceeded {} bytes",
                            limits.max_string_bytes
                        )));
                    }
                    stack.push((child, child_depth));
                }
            }
        }
    }
    input.validate(limits).map_err(|error| {
        run_input_rejected(format!(
            "a run input exceeded the configured value limits: {}",
            error.message()
        ))
    })
}

#[cfg(test)]
mod tests {
    use freya_kernel::KernelName;

    use super::*;
    use crate::run_protocol::RunInputSequence;

    fn test_run() -> RunId {
        RunId::from_name(KernelName::from_string("freya.run.queue.test".to_owned()))
    }

    fn expect_ok<T>(result: Result<T, RuntimeError>, label: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{label}: {error}"),
        }
    }

    fn expect_err(result: Result<RunInputSequence, RuntimeError>, label: &str) -> RuntimeError {
        match result {
            Ok(sequence) => panic!("{label}: expected rejection, got sequence {sequence:?}"),
            Err(error) => error,
        }
    }

    fn expect_popped(queue: &mut RunInputQueue, run: &RunId, label: &str) -> RunInput {
        match queue.pop_front(run) {
            Some(input) => input,
            None => panic!("{label}: expected a queued input"),
        }
    }

    #[test]
    fn inputs_dequeue_in_fifo_order_with_monotonic_sequences() {
        let limits = ValueLimits::default();
        let run = test_run();
        let mut queue = RunInputQueue::new(4);
        let first = expect_ok(
            queue.push(HostValue::String("one".to_owned()), &limits),
            "first input",
        );
        let second = expect_ok(
            queue.push(HostValue::String("two".to_owned()), &limits),
            "second input",
        );
        assert_eq!(first, RunInputSequence::FIRST);
        assert_eq!(first.next(), Some(second));
        assert!(second > first);

        let dequeued_first = expect_popped(&mut queue, &run, "first dequeue");
        assert_eq!(dequeued_first.run_id(), &run);
        assert_eq!(dequeued_first.sequence(), first);
        assert_eq!(dequeued_first.input(), &HostValue::String("one".to_owned()));
        assert_eq!(
            dequeued_first.into_input(),
            HostValue::String("one".to_owned())
        );

        let dequeued_second = expect_popped(&mut queue, &run, "second dequeue");
        assert_eq!(dequeued_second.sequence(), second);
        assert_eq!(
            dequeued_second.input(),
            &HostValue::String("two".to_owned())
        );
        assert!(queue.pop_front(&run).is_none());

        let third = expect_ok(
            queue.push(HostValue::String("three".to_owned()), &limits),
            "third input",
        );
        assert_eq!(second.next(), Some(third));
        assert!(
            third > second,
            "draining the queue must not reuse or rewind sequences"
        );
    }

    #[test]
    fn a_full_queue_rejects_immediately_without_consuming_a_sequence() {
        let limits = ValueLimits::default();
        let run = test_run();
        let mut queue = RunInputQueue::new(2);
        let first = expect_ok(queue.push(HostValue::Integer(1), &limits), "first input");
        let second = expect_ok(queue.push(HostValue::Integer(2), &limits), "second input");
        let full = expect_err(
            queue.push(HostValue::Integer(3), &limits),
            "third input on a full queue",
        );
        assert_eq!(full.code(), RuntimeErrorCode::RunInputRejected);
        assert!(full.message().contains("full"));
        assert_eq!(queue.len(), 2);

        let dequeued = expect_popped(&mut queue, &run, "first dequeue");
        assert_eq!(dequeued.sequence(), first);
        let third = expect_ok(
            queue.push(HostValue::Integer(4), &limits),
            "input after freeing a slot",
        );
        assert_eq!(second.next(), Some(third));
        let dequeued_second = expect_popped(&mut queue, &run, "second dequeue");
        assert_eq!(dequeued_second.sequence(), second);
        assert_eq!(dequeued_second.input(), &HostValue::Integer(2));
        let dequeued_third = expect_popped(&mut queue, &run, "third dequeue");
        assert_eq!(dequeued_third.sequence(), third);
        assert_eq!(dequeued_third.input(), &HostValue::Integer(4));
    }

    #[test]
    fn invalid_inputs_are_rejected_without_consuming_a_sequence() {
        let limits = ValueLimits::new(2, 2, 4);
        let mut queue = RunInputQueue::new(8);

        let mut deep = HostValue::Null;
        for _ in 0..3 {
            deep = HostValue::Array(vec![deep]);
        }
        let invalid_values = [
            HostValue::Float(f64::NAN),
            HostValue::Float(f64::INFINITY),
            HostValue::String("12345".to_owned()),
            HostValue::Array(vec![HostValue::Null; 3]),
            deep,
            HostValue::map([("12345".to_owned(), HostValue::Null)]),
        ];
        for value in invalid_values {
            let error = expect_err(
                queue.push(value.clone(), &limits),
                &format!("oversized input {value:?}"),
            );
            assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
        }
        assert_eq!(queue.len(), 0);

        let first = expect_ok(
            queue.push(HostValue::String("ok".to_owned()), &limits),
            "valid input after rejected values",
        );
        assert_eq!(first, RunInputSequence::FIRST);
    }

    #[test]
    fn whole_value_budgets_reject_run_inputs() {
        let limits = ValueLimits {
            max_total_values: 2,
            ..ValueLimits::default()
        };
        let error = match validate_run_input(
            &HostValue::Array(vec![HostValue::Null, HostValue::Null]),
            &limits,
        ) {
            Ok(()) => panic!("array exceeding the total value budget was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
        let limits = ValueLimits {
            max_total_string_bytes: 4,
            ..ValueLimits::default()
        };
        let error = match validate_run_input(
            &HostValue::Array(vec![
                HostValue::String("abc".to_owned()),
                HostValue::String("de".to_owned()),
            ]),
            &limits,
        ) {
            Ok(()) => panic!("strings exceeding the total byte budget were accepted"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::RunInputRejected);
    }

    #[test]
    fn clearing_drops_pending_inputs_and_exhaustion_rejects() {
        let limits = ValueLimits::default();
        let run = test_run();
        let mut queue = RunInputQueue::new(4);
        let first = expect_ok(queue.push(HostValue::Integer(1), &limits), "first input");
        let second = expect_ok(queue.push(HostValue::Integer(2), &limits), "second input");
        assert_eq!(queue.len(), 2);
        queue.clear();
        assert_eq!(queue.len(), 0);
        assert!(queue.pop_front(&run).is_none());

        let next = expect_ok(
            queue.push(HostValue::Integer(3), &limits),
            "input after clear",
        );
        assert_eq!(second.next(), Some(next));
        assert!(first < second && second < next);

        queue.next_sequence = None;
        let exhausted = expect_err(
            queue.push(HostValue::Integer(4), &limits),
            "input with an exhausted sequence space",
        );
        assert_eq!(exhausted.code(), RuntimeErrorCode::RunInputRejected);
        assert!(exhausted.message().contains("exhausted"));
    }
}
