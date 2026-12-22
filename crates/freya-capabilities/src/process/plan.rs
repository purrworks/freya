//! Validated execution plan handed to a replaceable process runner.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use freya_kernel::Cancellation;

use super::limits::ProcessLimits;

/// One fully resolved, bounded process invocation.
///
/// The adapter creates a plan only after authority, sandbox, allowlist and
/// argument validation succeed. A replaceable [`ProcessRunner`](super::ProcessRunner)
/// receives the plan as read-only data and must honor the executable path,
/// arguments, working directory, environment, output quotas, deadline and
/// cancellation token. The environment map can carry host-configured values,
/// so its [`fmt::Debug`] output lists variable names only.
#[derive(Clone)]
pub struct ProcessPlan {
    executable: PathBuf,
    args: Vec<String>,
    working_directory: PathBuf,
    environment: BTreeMap<String, String>,
    stdout_limit: usize,
    stderr_limit: usize,
    timeout: Duration,
    cancellation: Option<Cancellation>,
}

impl ProcessPlan {
    pub(crate) fn new(
        executable: PathBuf,
        args: Vec<String>,
        working_directory: PathBuf,
        environment: BTreeMap<String, String>,
        limits: &ProcessLimits,
        timeout: Duration,
        cancellation: Option<Cancellation>,
    ) -> Self {
        Self {
            executable,
            args,
            working_directory,
            environment,
            stdout_limit: limits.max_stdout_bytes(),
            stderr_limit: limits.max_stderr_bytes(),
            timeout,
            cancellation,
        }
    }

    /// Returns the absolute path of the allowlisted executable.
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// Returns the literal argument list.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Returns the fixed child working directory.
    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    /// Returns the complete host-owned child environment.
    pub fn environment(&self) -> &BTreeMap<String, String> {
        &self.environment
    }

    /// Returns the maximum captured stdout bytes.
    pub const fn stdout_limit(&self) -> usize {
        self.stdout_limit
    }

    /// Returns the maximum captured stderr bytes.
    pub const fn stderr_limit(&self) -> usize {
        self.stderr_limit
    }

    /// Returns the effective process deadline duration.
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Returns the host cancellation token, when present.
    pub fn cancellation(&self) -> Option<&Cancellation> {
        self.cancellation.as_ref()
    }
}

impl fmt::Debug for ProcessPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let environment_names: Vec<&str> = self.environment.keys().map(String::as_str).collect();
        formatter
            .debug_struct("ProcessPlan")
            .field("executable", &self.executable)
            .field("argument_count", &self.args.len())
            .field("working_directory", &self.working_directory)
            .field("environment_variables", &environment_names)
            .field("stdout_limit", &self.stdout_limit)
            .field("stderr_limit", &self.stderr_limit)
            .field("timeout", &self.timeout)
            .field("has_cancellation", &self.cancellation.is_some())
            .finish()
    }
}
