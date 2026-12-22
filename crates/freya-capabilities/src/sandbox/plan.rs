//! Validated sandbox execution plan handed to a replaceable enforcer.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use freya_kernel::Cancellation;

use super::enforcement::SandboxEnforcement;
use super::path::SandboxPath;
use super::policy::SandboxPolicy;
use super::request::SandboxRequest;
use super::version::SandboxVersion;
use crate::network::NetworkHost;

/// One fully resolved, bounded and authorized sandbox operation plan.
///
/// The adapter creates a plan only after authority, program, path, host,
/// argument, deadline, enforcement and cancellation validation succeed. A
/// replaceable [`SandboxEnforcer`](super::SandboxEnforcer) receives the plan as
/// read-only data and must honor its executable, arguments, working directory,
/// environment, approved read/write scopes, approved network hosts, output
/// quotas, deadline, cancellation token and enforcement boundary. The
/// environment map can carry host-configured values, so its [`fmt::Debug`]
/// output lists variable names only.
#[derive(Clone)]
pub struct SandboxPlan {
    version: SandboxVersion,
    executable: PathBuf,
    args: Vec<String>,
    working_directory: PathBuf,
    environment: BTreeMap<String, String>,
    read_scopes: Vec<SandboxPath>,
    write_scopes: Vec<SandboxPath>,
    network_hosts: Vec<NetworkHost>,
    stdout_limit: usize,
    stderr_limit: usize,
    timeout: Duration,
    enforcement: SandboxEnforcement,
    cancellation: Option<Cancellation>,
}

impl SandboxPlan {
    pub(crate) fn new(
        policy: &SandboxPolicy,
        request: &SandboxRequest,
        executable: PathBuf,
        working_directory: PathBuf,
        timeout: Duration,
        enforcement: SandboxEnforcement,
        cancellation: Option<Cancellation>,
    ) -> Self {
        let limits = policy.limits();
        Self {
            version: policy.version(),
            executable,
            args: request.args().to_vec(),
            working_directory,
            environment: policy.environment().clone(),
            read_scopes: request.read_scopes().to_vec(),
            write_scopes: request.write_scopes().to_vec(),
            network_hosts: request.network_hosts().to_vec(),
            stdout_limit: limits.max_stdout_bytes(),
            stderr_limit: limits.max_stderr_bytes(),
            timeout,
            enforcement,
            cancellation,
        }
    }

    /// Returns the sandbox vocabulary version carried by this plan.
    pub const fn version(&self) -> SandboxVersion {
        self.version
    }

    /// Returns the absolute path of the allowlisted executable.
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// Returns the literal argument list.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Returns the fixed working directory.
    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    /// Returns the complete host-owned environment.
    pub fn environment(&self) -> &BTreeMap<String, String> {
        &self.environment
    }

    /// Returns the authorized exact filesystem read scopes.
    pub fn read_scopes(&self) -> &[SandboxPath] {
        &self.read_scopes
    }

    /// Returns the authorized exact filesystem write scopes.
    pub fn write_scopes(&self) -> &[SandboxPath] {
        &self.write_scopes
    }

    /// Returns the authorized exact network hosts.
    pub fn network_hosts(&self) -> &[NetworkHost] {
        &self.network_hosts
    }

    /// Returns the maximum captured stdout bytes.
    pub const fn stdout_limit(&self) -> usize {
        self.stdout_limit
    }

    /// Returns the maximum captured stderr bytes.
    pub const fn stderr_limit(&self) -> usize {
        self.stderr_limit
    }

    /// Returns the effective sandbox deadline duration.
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Returns the confinement boundary the configured backend guarantees for
    /// this plan.
    pub const fn enforced_enforcement(&self) -> SandboxEnforcement {
        self.enforcement
    }

    /// Returns the host cancellation token, when present.
    pub fn cancellation(&self) -> Option<&Cancellation> {
        self.cancellation.as_ref()
    }
}

impl fmt::Debug for SandboxPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let environment_names: Vec<&str> = self.environment.keys().map(String::as_str).collect();
        formatter
            .debug_struct("SandboxPlan")
            .field("version", &self.version)
            .field("executable", &self.executable)
            .field("argument_count", &self.args.len())
            .field("working_directory", &self.working_directory)
            .field("environment_variables", &environment_names)
            .field("read_scopes", &self.read_scopes)
            .field("write_scopes", &self.write_scopes)
            .field("network_hosts", &self.network_hosts)
            .field("stdout_limit", &self.stdout_limit)
            .field("stderr_limit", &self.stderr_limit)
            .field("timeout", &self.timeout)
            .field("enforced_enforcement", &self.enforcement)
            .field("has_cancellation", &self.cancellation.is_some())
            .finish()
    }
}
