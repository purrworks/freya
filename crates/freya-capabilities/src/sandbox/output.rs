//! Captured bounded output of one completed sandbox operation.

/// Captured output and exit outcome of one completed sandbox operation.
///
/// Both byte streams are bounded by the adapter's configured quotas; exceeding
/// a quota is rejected with
/// [`SandboxErrorCode::OutputLimitExceeded`](super::SandboxErrorCode::OutputLimitExceeded)
/// instead of returning truncated output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
    success: bool,
}

impl SandboxOutput {
    /// Creates a captured sandbox output record.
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

    /// Returns whether the operation exited successfully.
    pub const fn is_success(&self) -> bool {
        self.success
    }

    /// Consumes the output into its captured parts.
    pub fn into_parts(self) -> (Vec<u8>, Vec<u8>, Option<i32>, bool) {
        (self.stdout, self.stderr, self.exit_code, self.success)
    }
}
