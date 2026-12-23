//! Runtime-owned bounded structured diagnostic log sink.
//!
//! `freya.log` records dispatched through
//! [`RuntimeDispatcher`](crate::dispatcher::RuntimeDispatcher) enter one
//! runtime-wide, bounded, in-memory sink and are read by the host through
//! [`RuntimeHandle`](crate::RuntimeHandle). Log records are diagnostic data
//! only: they need no capability grant, and they are never durable
//! `eventlog/v1` entries.
//!
//! The sink accepts records up to its configured capacity and never evicts an
//! accepted record. When it is full, a new record is rejected with
//! [`RuntimeErrorCode::LogFull`] (observed by Lua as `QUEUE_FULL`) so existing
//! diagnostics stay readable until the host drains or clears them. The
//! runtime log sequence starts at 1, increases for every accepted record and
//! is never reused, even after draining or clearing.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use freya_lua_host::{HostLogLevel, HostValue, LuaHostError, LuaHostErrorCode, ValueLimits};

use crate::error::{RuntimeError, RuntimeErrorCode};

/// Default maximum number of structured diagnostic records retained by one
/// runtime's bounded log sink.
pub(crate) const DEFAULT_LOG_CAPACITY: usize = 256;

/// One owned structured diagnostic record accepted by the runtime log sink.
///
/// The record carries only owned, bounded data. Lua supplies the closed
/// [`HostLogLevel`], the bounded UTF-8 [`RuntimeLogRecord::message`] and the
/// bounded [`RuntimeLogRecord::fields`] map; the runtime derives the caller
/// identity fields and the sink assigns the monotonic
/// [`RuntimeLogRecord::sequence`]. Fields supplied by Lua never replace or
/// alter the caller identity, including fields named `app`, `instance`, `run`
/// or `plugin`.
///
/// A log record is an in-memory runtime diagnostic, not a durable EventLog
/// entry. It holds no Lua state, runtime context, kernel handle, capability
/// object, executor handle or frontend type.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeLogRecord {
    /// The runtime-wide monotonic sequence assigned when the record was
    /// accepted. The first record has sequence 1; the sequence is never
    /// reused, even after the sink is drained or cleared.
    pub sequence: u64,
    /// The closed severity level supplied by `freya.log`.
    pub level: HostLogLevel,
    /// The bounded UTF-8 diagnostic message supplied by `freya.log`.
    pub message: String,
    /// The bounded structured fields supplied by `freya.log`; an empty map
    /// when the Lua call omitted them.
    pub fields: BTreeMap<String, HostValue>,
    /// The application package identity derived from the Rust-owned
    /// [`CallContext`](freya_lua_host::CallContext).
    pub app_id: Option<String>,
    /// The app-instance identity derived from the Rust-owned call context.
    pub instance_id: Option<String>,
    /// The optional run identity derived from the Rust-owned call context.
    pub run_id: Option<String>,
    /// The plugin identity derived from the Rust-owned call context.
    pub plugin_id: Option<String>,
}

/// The Rust-derived caller identity attached to one accepted log record.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LogCaller {
    pub(crate) app_id: Option<String>,
    pub(crate) instance_id: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) plugin_id: Option<String>,
}

/// One runtime-wide bounded in-memory structured log sink.
pub(crate) struct LogSink {
    capacity: usize,
    state: Mutex<LogSinkState>,
}

struct LogSinkState {
    records: VecDeque<RuntimeLogRecord>,
    next_sequence: Option<u64>,
}

impl LogSink {
    /// Creates an empty sink with a fixed capacity and the first sequence.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(LogSinkState {
                records: VecDeque::new(),
                next_sequence: Some(1),
            }),
        }
    }

    /// Returns the configured record capacity.
    pub(crate) const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns how many records are currently retained.
    pub(crate) fn count(&self) -> usize {
        lock(&self.state).records.len()
    }

    /// Returns every retained record in ascending sequence order.
    pub(crate) fn records(&self) -> Vec<RuntimeLogRecord> {
        lock(&self.state).records.iter().cloned().collect()
    }

    /// Returns up to `limit` retained records whose sequence is strictly
    /// greater than `after_sequence`, in ascending sequence order.
    pub(crate) fn records_after(&self, after_sequence: u64, limit: usize) -> Vec<RuntimeLogRecord> {
        if limit == 0 {
            return Vec::new();
        }
        lock(&self.state)
            .records
            .iter()
            .filter(|record| record.sequence > after_sequence)
            .take(limit)
            .cloned()
            .collect()
    }

    /// Appends one validated record, assigning the next never-reused sequence.
    ///
    /// A full sink rejects the record with [`RuntimeErrorCode::LogFull`]
    /// without evicting any existing record and without consuming a sequence.
    pub(crate) fn push(
        &self,
        level: HostLogLevel,
        message: String,
        fields: BTreeMap<String, HostValue>,
        caller: LogCaller,
    ) -> Result<(), RuntimeError> {
        let mut state = lock(&self.state);
        if state.records.len() >= self.capacity {
            return Err(RuntimeError::new(
                RuntimeErrorCode::LogFull,
                format!(
                    "the bounded runtime log sink is full at its capacity of {}; drain or clear log records before logging more",
                    self.capacity
                ),
            ));
        }
        let sequence = state.next_sequence.ok_or_else(|| {
            RuntimeError::new(
                RuntimeErrorCode::LogRejected,
                "the runtime log sequence space is exhausted",
            )
        })?;
        state.next_sequence = sequence.checked_add(1);
        state.records.push_back(RuntimeLogRecord {
            sequence,
            level,
            message,
            fields,
            app_id: caller.app_id,
            instance_id: caller.instance_id,
            run_id: caller.run_id,
            plugin_id: caller.plugin_id,
        });
        Ok(())
    }

    /// Removes and returns every retained record in ascending sequence order.
    ///
    /// Capacity is freed; the next accepted record keeps increasing the
    /// sequence and never reuses a drained sequence.
    pub(crate) fn drain(&self) -> Vec<RuntimeLogRecord> {
        let mut state = lock(&self.state);
        state.records.drain(..).collect()
    }

    /// Removes every retained record, frees capacity and returns how many
    /// records were removed.
    pub(crate) fn clear(&self) -> usize {
        let mut state = lock(&self.state);
        let count = state.records.len();
        state.records.clear();
        count
    }
}

/// Validates one log message against the runtime value limits.
pub(crate) fn validate_log_message(
    message: &str,
    limits: &ValueLimits,
) -> Result<(), LuaHostError> {
    if message.len() > limits.max_string_bytes {
        return Err(LuaHostError::new(
            LuaHostErrorCode::ValueLimitExceeded,
            format!("the log message exceeded {} bytes", limits.max_string_bytes),
        ));
    }
    Ok(())
}

/// Validates one log field map against the runtime value limits without
/// recursing on the caller's stack.
///
/// Rejection messages never echo message text, field keys or values so a
/// credential placed in a field cannot leak through a diagnostic error.
pub(crate) fn validate_log_fields(
    fields: &BTreeMap<String, HostValue>,
    limits: &ValueLimits,
) -> Result<(), LuaHostError> {
    if fields.len() > limits.max_items {
        return Err(limit_exceeded(format!(
            "the log fields map exceeded {} entries",
            limits.max_items
        )));
    }
    let mut stack: Vec<(&HostValue, usize)> = Vec::with_capacity(fields.len());
    let mut total_values = 1usize;
    let mut total_string_bytes = 0usize;
    for (key, value) in fields {
        if key.len() > limits.max_string_bytes {
            return Err(limit_exceeded(format!(
                "a log field key exceeded {} bytes",
                limits.max_string_bytes
            )));
        }
        total_values = total_values.saturating_add(1);
        total_string_bytes = total_string_bytes.saturating_add(key.len());
        stack.push((value, 1));
    }
    while let Some((value, depth)) = stack.pop() {
        total_values = total_values.saturating_add(1);
        if total_values > limits.max_total_values {
            return Err(limit_exceeded(format!(
                "log fields exceeded the total budget of {} values",
                limits.max_total_values
            )));
        }
        match value {
            HostValue::Null | HostValue::Bool(_) | HostValue::Integer(_) => {}
            HostValue::Float(number) => {
                if !number.is_finite() {
                    return Err(LuaHostError::new(
                        LuaHostErrorCode::ValueInvalid,
                        "a log field number must be finite",
                    ));
                }
            }
            HostValue::String(text) => {
                if text.len() > limits.max_string_bytes {
                    return Err(limit_exceeded(format!(
                        "a log field string exceeded {} bytes",
                        limits.max_string_bytes
                    )));
                }
                total_string_bytes = total_string_bytes.saturating_add(text.len());
                if total_string_bytes > limits.max_total_string_bytes {
                    return Err(limit_exceeded(format!(
                        "log field strings exceeded the total budget of {} bytes",
                        limits.max_total_string_bytes
                    )));
                }
            }
            HostValue::Array(values) => {
                if values.len() > limits.max_items {
                    return Err(limit_exceeded(format!(
                        "a log field array exceeded {} entries",
                        limits.max_items
                    )));
                }
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(limit_exceeded(format!(
                        "log field nesting exceeded {} levels",
                        limits.max_depth
                    )));
                }
                for child in values {
                    stack.push((child, child_depth));
                }
            }
            HostValue::Map(values) => {
                if values.len() > limits.max_items {
                    return Err(limit_exceeded(format!(
                        "a log field map exceeded {} entries",
                        limits.max_items
                    )));
                }
                let child_depth = depth + 1;
                if child_depth > limits.max_depth {
                    return Err(limit_exceeded(format!(
                        "log field nesting exceeded {} levels",
                        limits.max_depth
                    )));
                }
                for (key, child) in values {
                    if key.len() > limits.max_string_bytes {
                        return Err(limit_exceeded(format!(
                            "a log field key exceeded {} bytes",
                            limits.max_string_bytes
                        )));
                    }
                    total_values = total_values.saturating_add(1);
                    if total_values > limits.max_total_values {
                        return Err(limit_exceeded(format!(
                            "log fields exceeded the total budget of {} values",
                            limits.max_total_values
                        )));
                    }
                    total_string_bytes = total_string_bytes.saturating_add(key.len());
                    if total_string_bytes > limits.max_total_string_bytes {
                        return Err(limit_exceeded(format!(
                            "log field strings exceeded the total budget of {} bytes",
                            limits.max_total_string_bytes
                        )));
                    }
                    stack.push((child, child_depth));
                }
            }
        }
    }
    if total_string_bytes > limits.max_total_string_bytes {
        return Err(limit_exceeded(format!(
            "log field strings exceeded the total budget of {} bytes",
            limits.max_total_string_bytes
        )));
    }
    Ok(())
}

fn limit_exceeded(message: impl Into<String>) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::ValueLimitExceeded, message)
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

    fn caller() -> LogCaller {
        LogCaller {
            app_id: Some("log.app".to_owned()),
            instance_id: Some("freya.instance.1".to_owned()),
            run_id: None,
            plugin_id: Some("log.app".to_owned()),
        }
    }

    #[test]
    fn a_full_sink_rejects_new_records_without_evicting_or_reusing_sequences() {
        let sink = LogSink::new(2);
        for message in ["first", "second"] {
            assert!(sink
                .push(
                    HostLogLevel::Info,
                    message.to_owned(),
                    BTreeMap::new(),
                    caller()
                )
                .is_ok());
        }
        let full = match sink.push(
            HostLogLevel::Warn,
            "third".to_owned(),
            BTreeMap::new(),
            caller(),
        ) {
            Ok(()) => panic!("a full sink must reject a new record"),
            Err(error) => error,
        };
        assert_eq!(full.code(), RuntimeErrorCode::LogFull);
        assert_eq!(
            sink.records()
                .iter()
                .map(|record| record.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(sink.drain().len(), 2);
        assert_eq!(sink.count(), 0);
        assert!(sink
            .push(
                HostLogLevel::Error,
                "after drain".to_owned(),
                BTreeMap::new(),
                caller()
            )
            .is_ok());
        let records = sink.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].sequence, 3);
        assert_eq!(sink.clear(), 1);
    }

    #[test]
    fn field_validation_reuses_the_runtime_value_limits() {
        let limits = ValueLimits::new(2, 2, 8);
        let fields = BTreeMap::from([
            ("key".to_owned(), HostValue::String("12345678".to_owned())),
            ("count".to_owned(), HostValue::Integer(2)),
        ]);
        assert!(validate_log_fields(&fields, &limits).is_ok());

        let oversized =
            BTreeMap::from([("key".to_owned(), HostValue::String("123456789".to_owned()))]);
        let error = match validate_log_fields(&oversized, &limits) {
            Ok(()) => panic!("an oversized field must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);

        let too_many = BTreeMap::from([
            ("a".to_owned(), HostValue::Null),
            ("b".to_owned(), HostValue::Null),
            ("c".to_owned(), HostValue::Null),
        ]);
        let error = match validate_log_fields(&too_many, &limits) {
            Ok(()) => panic!("an oversized field map must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);

        let non_finite = BTreeMap::from([("value".to_owned(), HostValue::Float(f64::NAN))]);
        let error = match validate_log_fields(&non_finite, &limits) {
            Ok(()) => panic!("a non-finite field must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueInvalid);

        let deep = BTreeMap::from([(
            "a".to_owned(),
            HostValue::map([(
                "b".to_owned(),
                HostValue::map([("c".to_owned(), HostValue::Integer(1))]),
            )]),
        )]);
        let error = match validate_log_fields(&deep, &limits) {
            Ok(()) => panic!("too deep a field must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);

        let total_values = ValueLimits {
            max_total_values: 2,
            ..ValueLimits::default()
        };
        let many_values = BTreeMap::from([(
            "items".to_owned(),
            HostValue::Array(vec![HostValue::Null, HostValue::Null]),
        )]);
        let error = match validate_log_fields(&many_values, &total_values) {
            Ok(()) => panic!("fields exceeding the total value budget must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);

        let total_bytes = ValueLimits {
            max_total_string_bytes: 4,
            ..ValueLimits::default()
        };
        let many_bytes = BTreeMap::from([
            ("a".to_owned(), HostValue::String("xy".to_owned())),
            ("b".to_owned(), HostValue::String("zw".to_owned())),
        ]);
        let error = match validate_log_fields(&many_bytes, &total_bytes) {
            Ok(()) => panic!("fields exceeding the total string budget must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.code(), LuaHostErrorCode::ValueLimitExceeded);
    }
}
