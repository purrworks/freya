//! Host-configured closed sandbox confinement and execution policy.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use super::error::{SandboxError, SandboxErrorCode};
use super::limits::SandboxLimits;
use super::path::SandboxPath;
use super::version::SandboxVersion;
use crate::network::NetworkHost;
use crate::process::validate_program_name;

const MAX_PROGRAMS: usize = 32;
const MAX_READ_SCOPES: usize = 32;
const MAX_WRITE_SCOPES: usize = 16;
const MAX_NETWORK_HOSTS: usize = 32;
const MAX_ENVIRONMENT_VARIABLES: usize = 64;
const MAX_ENVIRONMENT_NAME_BYTES: usize = 128;
const MAX_ENVIRONMENT_VALUE_BYTES: usize = 4096;

/// Host-owned closed sandbox policy (`sandbox/v1`).
///
/// A policy maps validated program keys to absolute host-resolved executable
/// paths, fixes the child working directory and host-owned environment, and
/// bounds the filesystem read/write scopes and exact network hosts a sandbox
/// operation may use. Requests never supply an executable path, working
/// directory, environment variable or raw filesystem path, so ambient `PATH`
/// lookup, relative path traversal and environment injection cannot be spelled
/// through the adapter.
///
/// Policy entries are bounded and duplicates, root-only or unsafe paths,
/// oversized allowlists and invalid environment entries are rejected when
/// configured instead of being silently ignored. The policy is plain data and
/// carries no OS handle; it describes host policy only, while the configured
/// execution enforcer determines whether OS isolation is actually available.
#[derive(Clone, PartialEq, Eq)]
pub struct SandboxPolicy {
    version: SandboxVersion,
    limits: SandboxLimits,
    executables: BTreeMap<String, SandboxPath>,
    working_directory: Option<SandboxPath>,
    environment: BTreeMap<String, String>,
    read_scopes: Vec<SandboxPath>,
    write_scopes: Vec<SandboxPath>,
    network_hosts: Vec<NetworkHost>,
}

impl SandboxPolicy {
    /// Maximum number of executable program keys one policy may map.
    pub const MAX_PROGRAMS: usize = MAX_PROGRAMS;

    /// Maximum number of filesystem read scopes one policy may approve.
    pub const MAX_READ_SCOPES: usize = MAX_READ_SCOPES;

    /// Maximum number of filesystem write scopes one policy may approve.
    pub const MAX_WRITE_SCOPES: usize = MAX_WRITE_SCOPES;

    /// Maximum number of exact network hosts one policy may approve.
    pub const MAX_NETWORK_HOSTS: usize = MAX_NETWORK_HOSTS;

    /// Maximum number of host-owned environment variables one policy may set.
    pub const MAX_ENVIRONMENT_VARIABLES: usize = MAX_ENVIRONMENT_VARIABLES;

    /// Creates an empty sandbox policy with validated limits.
    ///
    /// At least one executable and a fixed working directory must be added
    /// before a [`SandboxAdapter`](super::SandboxAdapter) accepts the policy.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] when the limits are
    /// unusable.
    pub fn new(limits: SandboxLimits) -> Result<Self, SandboxError> {
        limits.validate()?;
        Ok(Self {
            version: SandboxVersion::CURRENT,
            limits,
            executables: BTreeMap::new(),
            working_directory: None,
            environment: BTreeMap::new(),
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            network_hosts: Vec::new(),
        })
    }

    /// Returns the sandbox vocabulary version carried by this policy.
    pub const fn version(&self) -> SandboxVersion {
        self.version
    }

    /// Returns the configured sandbox limits.
    pub const fn limits(&self) -> &SandboxLimits {
        &self.limits
    }

    /// Adds one program key mapped to an absolute host-resolved executable
    /// path.
    ///
    /// The program key follows the lowercase dot-separated identifier rules
    /// and the executable path must be an absolute, UTF-8, control-free,
    /// wildcard-free path below the filesystem root. Duplicate keys and
    /// over-limit or unusable paths are rejected.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] for an invalid or duplicate
    /// program key, an unusable executable path, a duplicate registration or
    /// an allowlist beyond [`SandboxPolicy::MAX_PROGRAMS`].
    pub fn with_executable(
        mut self,
        program: impl Into<String>,
        executable: impl Into<PathBuf>,
    ) -> Result<Self, SandboxError> {
        let program = program.into();
        validate_program_name(&program).map_err(invalid_config)?;
        if self.executables.contains_key(&program) {
            return Err(invalid_config(format!(
                "sandbox program key `{program}` is already registered"
            )));
        }
        if self.executables.len() >= Self::MAX_PROGRAMS {
            return Err(invalid_config(format!(
                "a sandbox policy may register at most {} programs",
                Self::MAX_PROGRAMS
            )));
        }
        let executable = SandboxPath::new(executable).map_err(policy_path)?;
        let _previous = self.executables.insert(program, executable);
        Ok(self)
    }

    /// Sets the fixed working directory used for every sandbox operation.
    ///
    /// The path must be an absolute, host-resolved confined path. No child
    /// inherits the host's ambient current directory.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] for an unusable path.
    pub fn with_working_directory(
        mut self,
        directory: impl Into<PathBuf>,
    ) -> Result<Self, SandboxError> {
        let directory = SandboxPath::new(directory).map_err(policy_path)?;
        self.working_directory = Some(directory);
        Ok(self)
    }

    /// Adds one host-owned child environment variable.
    ///
    /// The child environment is cleared before these entries are applied, so
    /// the host process's ambient environment is never inherited. Names are
    /// bounded ASCII identifiers and values are bounded UTF-8 without NUL or
    /// control bytes. Duplicate names are rejected.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] for an invalid or duplicate
    /// name, an unusable value or too many variables.
    pub fn with_environment(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, SandboxError> {
        let name = name.into();
        let value = value.into();
        validate_environment_name(&name).map_err(invalid_config)?;
        validate_environment_value(&value).map_err(invalid_config)?;
        if self.environment.contains_key(&name) {
            return Err(invalid_config(format!(
                "sandbox environment variable `{name}` is already configured"
            )));
        }
        if self.environment.len() >= Self::MAX_ENVIRONMENT_VARIABLES {
            return Err(invalid_config(format!(
                "a sandbox policy may configure at most {} environment variables",
                Self::MAX_ENVIRONMENT_VARIABLES
            )));
        }
        let _previous = self.environment.insert(name, value);
        Ok(self)
    }

    /// Adds one exact host-resolved filesystem read scope.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] for a duplicate scope or an
    /// allowlist beyond [`SandboxPolicy::MAX_READ_SCOPES`].
    pub fn with_read_scope(mut self, scope: SandboxPath) -> Result<Self, SandboxError> {
        insert_scope(&mut self.read_scopes, scope, Self::MAX_READ_SCOPES, "read")?;
        Ok(self)
    }

    /// Adds one exact host-resolved filesystem write scope.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] for a duplicate scope or an
    /// allowlist beyond [`SandboxPolicy::MAX_WRITE_SCOPES`].
    pub fn with_write_scope(mut self, scope: SandboxPath) -> Result<Self, SandboxError> {
        insert_scope(
            &mut self.write_scopes,
            scope,
            Self::MAX_WRITE_SCOPES,
            "write",
        )?;
        Ok(self)
    }

    /// Adds one exact approved network host.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidConfig`] for a duplicate host or an
    /// allowlist beyond [`SandboxPolicy::MAX_NETWORK_HOSTS`].
    pub fn with_network_host(mut self, host: NetworkHost) -> Result<Self, SandboxError> {
        match self.network_hosts.binary_search(&host) {
            Ok(_) => Err(invalid_config(format!(
                "sandbox network host `{host}` is already configured"
            ))),
            Err(index) => {
                if self.network_hosts.len() >= Self::MAX_NETWORK_HOSTS {
                    return Err(invalid_config(format!(
                        "a sandbox policy may approve at most {} network hosts",
                        Self::MAX_NETWORK_HOSTS
                    )));
                }
                self.network_hosts.insert(index, host);
                Ok(self)
            }
        }
    }

    /// Returns the allowlisted program keys in stable sorted order.
    pub fn allowed_programs(&self) -> Vec<&str> {
        self.executables.keys().map(String::as_str).collect()
    }

    /// Returns the fixed working directory, when configured.
    pub fn working_directory(&self) -> Option<&Path> {
        self.working_directory.as_ref().map(SandboxPath::as_path)
    }

    /// Returns the approved filesystem read scopes in stable sorted order.
    pub fn read_scopes(&self) -> &[SandboxPath] {
        &self.read_scopes
    }

    /// Returns the approved filesystem write scopes in stable sorted order.
    pub fn write_scopes(&self) -> &[SandboxPath] {
        &self.write_scopes
    }

    /// Returns the approved exact network hosts in stable sorted order.
    pub fn network_hosts(&self) -> &[NetworkHost] {
        &self.network_hosts
    }

    pub(crate) fn validate_complete(&self) -> Result<(), SandboxError> {
        if self.executables.is_empty() {
            return Err(invalid_config(
                "a sandbox policy requires at least one allowlisted executable program",
            ));
        }
        if self.working_directory.is_none() {
            return Err(invalid_config(
                "a sandbox policy requires a fixed working directory so no operation inherits the host working directory",
            ));
        }
        Ok(())
    }

    pub(crate) fn allows_program(&self, program: &str) -> bool {
        self.executables.contains_key(program)
    }

    pub(crate) fn program_path(&self, program: &str) -> Option<&Path> {
        self.executables.get(program).map(SandboxPath::as_path)
    }

    pub(crate) fn environment(&self) -> &BTreeMap<String, String> {
        &self.environment
    }

    pub(crate) fn allows_read_scope(&self, scope: &SandboxPath) -> bool {
        self.read_scopes.binary_search(scope).is_ok()
    }

    pub(crate) fn allows_write_scope(&self, scope: &SandboxPath) -> bool {
        self.write_scopes.binary_search(scope).is_ok()
    }

    pub(crate) fn allows_network_host(&self, host: &NetworkHost) -> bool {
        self.network_hosts.binary_search(host).is_ok()
    }
}

impl fmt::Debug for SandboxPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SandboxPolicy")
            .field("version", &self.version)
            .field("limits", &self.limits)
            .field("programs", &self.allowed_programs())
            .field("working_directory", &self.working_directory)
            .field("environment_variables", &self.environment.len())
            .field("read_scopes", &self.read_scopes)
            .field("write_scopes", &self.write_scopes)
            .field("network_hosts", &self.network_hosts)
            .finish()
    }
}

fn insert_scope(
    scopes: &mut Vec<SandboxPath>,
    scope: SandboxPath,
    limit: usize,
    kind: &str,
) -> Result<(), SandboxError> {
    match scopes.binary_search(&scope) {
        Ok(_) => Err(invalid_config(format!(
            "sandbox {kind} scope `{scope}` is already configured"
        ))),
        Err(index) => {
            if scopes.len() >= limit {
                return Err(invalid_config(format!(
                    "a sandbox policy may approve at most {limit} {kind} scopes"
                )));
            }
            scopes.insert(index, scope);
            Ok(())
        }
    }
}

fn validate_environment_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_ENVIRONMENT_NAME_BYTES {
        return Err(format!(
            "a sandbox environment variable name must be 1 to {MAX_ENVIRONMENT_NAME_BYTES} UTF-8 bytes"
        ));
    }
    let bytes = name.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return Err(
            "a sandbox environment variable name must start with an ASCII letter or `_`".to_owned(),
        );
    }
    if !bytes
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(
            "a sandbox environment variable name must contain only ASCII letters, digits and `_`"
                .to_owned(),
        );
    }
    Ok(())
}

fn validate_environment_value(value: &str) -> Result<(), String> {
    if value.len() > MAX_ENVIRONMENT_VALUE_BYTES {
        return Err(format!(
            "a sandbox environment variable value must not exceed {MAX_ENVIRONMENT_VALUE_BYTES} UTF-8 bytes"
        ));
    }
    if value
        .bytes()
        .any(|byte| byte == 0 || byte < 0x20 || byte == 0x7F)
    {
        return Err(
            "a sandbox environment variable value must not contain NUL or control bytes".to_owned(),
        );
    }
    Ok(())
}

fn policy_path(error: SandboxError) -> SandboxError {
    invalid_config(error.message().to_owned())
}

fn invalid_config(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::InvalidConfig, message)
}
