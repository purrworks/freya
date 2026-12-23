//! Process requests, sandbox requirements and captured process output.

use std::fmt;
use std::time::Duration;

use super::error::{ProcessError, ProcessErrorCode};

const MAX_PROGRAM_NAME_BYTES: usize = 128;
const MAX_PROGRAM_SEGMENT_BYTES: usize = 64;

/// The sandbox boundary a process request requires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessSandbox {
    /// Accepts the documented host-policy process boundary only: exact
    /// executable allowlist, cleared host-owned environment, fixed host
    /// working directory, argument validation, stdout/stderr quotas, deadline
    /// and cancellation termination plus direct-child reaping. No OS process,
    /// filesystem, network or resource isolation is provided.
    HostPolicyOnly,
    /// Requires OS sandbox isolation. This adapter cannot guarantee that
    /// boundary and rejects the request with
    /// [`ProcessErrorCode::SandboxUnavailable`] before spawning anything.
    OsIsolation,
}

/// One validated process request for a host-allowlisted program key.
///
/// A request never carries an executable path or environment map: the host
/// policy maps the program key to one absolute executable and owns the fixed
/// working directory and environment. Program names are bounded lowercase
/// dot-separated identifiers, so path separators and parent traversal cannot
/// spell an executable. Arguments are literal data (no shell is invoked) and
/// reject empty strings, control bytes and parent traversal segments.
#[derive(Clone, PartialEq, Eq)]
pub struct ProcessRequest {
    program: String,
    args: Vec<String>,
    timeout: Option<Duration>,
    sandbox: ProcessSandbox,
}

impl ProcessRequest {
    /// Creates a request for one allowlisted program key and literal arguments.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidRequest`] when `program` is empty,
    /// too long or not a valid lowercase dot-separated program key, and
    /// [`ProcessErrorCode::ArgumentDenied`] when any argument is empty,
    /// contains a control character or includes a parent traversal segment.
    /// Argument count and total size limits are checked when the request runs.
    pub fn new<I, S>(program: impl Into<String>, args: I) -> Result<Self, ProcessError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let program = program.into();
        validate_program_name(&program)
            .map_err(|message| ProcessError::new(ProcessErrorCode::InvalidRequest, message))?;
        let mut parsed_args = Vec::new();
        for arg in args {
            let arg = arg.into();
            validate_argument(&arg)?;
            parsed_args.push(arg);
        }
        Ok(Self {
            program,
            args: parsed_args,
            timeout: None,
            sandbox: ProcessSandbox::HostPolicyOnly,
        })
    }

    /// Returns the host-policy program key.
    pub fn program(&self) -> &str {
        &self.program
    }

    /// Returns the literal argument list.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Returns the explicitly selected timeout, when one was set.
    pub const fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Returns the sandbox boundary this request requires.
    pub const fn sandbox(&self) -> ProcessSandbox {
        self.sandbox
    }

    /// Selects an explicit positive process timeout.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidRequest`] when `timeout` is zero.
    /// Whether the timeout is within the adapter's configured maximum is
    /// checked when the request runs.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, ProcessError> {
        if timeout.is_zero() {
            return Err(ProcessError::new(
                ProcessErrorCode::InvalidRequest,
                "a process timeout of zero refuses every call",
            ));
        }
        self.timeout = Some(timeout);
        Ok(self)
    }

    /// Selects the required sandbox boundary for this request.
    pub fn with_sandbox(mut self, sandbox: ProcessSandbox) -> Self {
        self.sandbox = sandbox;
        self
    }
}

impl fmt::Debug for ProcessRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessRequest")
            .field("program", &self.program)
            .field("argument_count", &self.args.len())
            .field("timeout", &self.timeout)
            .field("sandbox", &self.sandbox)
            .finish()
    }
}

/// Captured output and exit outcome of one completed process.
///
/// Both byte streams are bounded by the adapter's configured quotas; exceeding
/// a quota terminates the child and returns
/// [`ProcessErrorCode::OutputLimitExceeded`](super::ProcessErrorCode::OutputLimitExceeded)
/// instead of returning truncated output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
    success: bool,
}

impl ProcessOutput {
    /// Creates a captured process output record.
    pub fn new(
        stdout: impl Into<Vec<u8>>,
        stderr: impl Into<Vec<u8>>,
        exit_code: Option<i32>,
        success: bool,
    ) -> Self {
        Self {
            stdout: stdout.into(),
            stderr: stderr.into(),
            exit_code,
            success,
        }
    }

    /// Returns the captured stdout bytes.
    pub fn stdout(&self) -> &[u8] {
        &self.stdout
    }

    /// Returns the captured stderr bytes.
    pub fn stderr(&self) -> &[u8] {
        &self.stderr
    }

    /// Returns the exit code when the platform reported one.
    pub const fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    /// Returns whether the child exited successfully.
    pub const fn is_success(&self) -> bool {
        self.success
    }

    /// Consumes the output into its captured parts.
    pub fn into_parts(self) -> (Vec<u8>, Vec<u8>, Option<i32>, bool) {
        (self.stdout, self.stderr, self.exit_code, self.success)
    }
}

pub(crate) fn validate_program_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_PROGRAM_NAME_BYTES {
        return Err(format!(
            "the process program name must be 1 to {MAX_PROGRAM_NAME_BYTES} UTF-8 bytes"
        ));
    }
    let valid = name.split('.').all(|segment| {
        if segment.is_empty() || segment.len() > MAX_PROGRAM_SEGMENT_BYTES {
            return false;
        }
        let bytes = segment.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        is_program_edge(first)
            && is_program_edge(last)
            && bytes.iter().all(|&byte| is_program_body(byte))
    });
    if !valid {
        return Err(
            "the process program name must be dot-separated lowercase ASCII segments of letters, digits, `_` or `-`, each starting and ending with a letter or digit"
                .to_owned(),
        );
    }
    Ok(())
}

fn validate_argument(arg: &str) -> Result<(), ProcessError> {
    if arg.is_empty() {
        return Err(argument_denied("process arguments must not be empty"));
    }
    if arg.chars().any(char::is_control) {
        return Err(argument_denied(
            "process arguments must not contain control characters",
        ));
    }
    if arg.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(argument_denied(
            "process arguments must not contain parent path traversal segments",
        ));
    }
    Ok(())
}

fn argument_denied(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::ArgumentDenied, message)
}

const fn is_program_edge(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

const fn is_program_body(byte: u8) -> bool {
    is_program_edge(byte) || byte == b'_' || byte == b'-'
}
