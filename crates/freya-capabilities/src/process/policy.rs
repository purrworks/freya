//! Host-configured closed executable, environment and working-directory policy.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use super::error::{ProcessError, ProcessErrorCode};
use super::limits::ProcessLimits;
use super::request::validate_program_name;

const MAX_ENVIRONMENT_VARIABLES: usize = 64;
const MAX_ENVIRONMENT_NAME_BYTES: usize = 128;
const MAX_ENVIRONMENT_VALUE_BYTES: usize = 4096;

/// Host-owned closed process execution policy.
///
/// A policy maps validated program keys to one absolute executable path each,
/// fixes the child working directory and defines the complete host-owned child
/// environment. The request never supplies an executable path, working
/// directory or environment variable, so ambient `PATH` lookup, relative path
/// traversal and environment injection cannot be spelled through the adapter.
///
/// The policy is a host-policy boundary only. It does not provide OS process,
/// filesystem, network or resource isolation; a request that requires OS
/// isolation fails closed with [`ProcessErrorCode::SandboxUnavailable`].
/// Adapter construction rejects an incomplete policy (no executable or no
/// working directory) instead of running with ambient defaults.
#[derive(Clone, PartialEq, Eq)]
pub struct ProcessPolicy {
    limits: ProcessLimits,
    executables: BTreeMap<String, PathBuf>,
    working_directory: Option<PathBuf>,
    environment: BTreeMap<String, String>,
}

impl ProcessPolicy {
    /// Creates an empty process policy with validated limits.
    ///
    /// At least one executable and a fixed working directory must be added
    /// before a [`ProcessAdapter`](super::ProcessAdapter) accepts the policy.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidConfig`] when the limits are
    /// unusable.
    pub fn new(limits: ProcessLimits) -> Result<Self, ProcessError> {
        limits.validate()?;
        Ok(Self {
            limits,
            executables: BTreeMap::new(),
            working_directory: None,
            environment: BTreeMap::new(),
        })
    }

    /// Adds one program key mapped to an absolute executable path.
    ///
    /// The program key follows the lowercase dot-separated identifier rules
    /// and the path must be absolute, UTF-8, control-free and free of `.` or
    /// `..` components. Duplicate keys and empty or directory-only paths are
    /// rejected.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidConfig`] for an invalid or duplicate
    /// program key, an unusable executable path or a duplicate registration.
    pub fn with_executable(
        mut self,
        program: impl Into<String>,
        executable: impl Into<PathBuf>,
    ) -> Result<Self, ProcessError> {
        let program = program.into();
        validate_program_name(&program).map_err(invalid_config)?;
        let executable = executable.into();
        validate_absolute_path(&executable, "executable", true).map_err(invalid_config)?;
        if self.executables.contains_key(&program) {
            return Err(invalid_config(format!(
                "process program key `{program}` is already registered"
            )));
        }
        let _previous = self.executables.insert(program, executable);
        Ok(self)
    }

    /// Sets the fixed working directory used for every child process.
    ///
    /// The path must be absolute, UTF-8, control-free and free of `.` or `..`
    /// components. No child inherits the host's ambient current directory.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidConfig`] for an unusable path.
    pub fn with_working_directory(
        mut self,
        directory: impl Into<PathBuf>,
    ) -> Result<Self, ProcessError> {
        let directory = directory.into();
        validate_absolute_path(&directory, "working directory", false).map_err(invalid_config)?;
        self.working_directory = Some(directory);
        Ok(self)
    }

    /// Adds one host-owned child environment variable.
    ///
    /// The child environment is cleared before these entries are applied, so
    /// the host process's ambient environment is never inherited. Names are
    /// bounded ASCII identifiers (letters, digits, `_`, not starting with a
    /// digit); values are bounded UTF-8 without NUL or control bytes. Duplicate
    /// names are rejected.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessErrorCode::InvalidConfig`] for an invalid or duplicate
    /// name, an unusable value or too many variables.
    pub fn with_environment(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, ProcessError> {
        let name = name.into();
        let value = value.into();
        validate_environment_name(&name).map_err(invalid_config)?;
        validate_environment_value(&value).map_err(invalid_config)?;
        if self.environment.contains_key(&name) {
            return Err(invalid_config(format!(
                "process environment variable `{name}` is already configured"
            )));
        }
        if self.environment.len() >= MAX_ENVIRONMENT_VARIABLES {
            return Err(invalid_config(format!(
                "a process policy may configure at most {MAX_ENVIRONMENT_VARIABLES} environment variables"
            )));
        }
        let _previous = self.environment.insert(name, value);
        Ok(self)
    }

    /// Returns the configured process limits.
    pub const fn limits(&self) -> &ProcessLimits {
        &self.limits
    }

    /// Returns the allowlisted program keys in stable sorted order.
    pub fn allowed_programs(&self) -> Vec<&str> {
        self.executables.keys().map(String::as_str).collect()
    }

    /// Returns the fixed working directory, when configured.
    pub fn working_directory(&self) -> Option<&Path> {
        self.working_directory.as_deref()
    }

    pub(crate) fn validate_complete(&self) -> Result<(), ProcessError> {
        if self.executables.is_empty() {
            return Err(invalid_config(
                "a process policy requires at least one allowlisted executable",
            ));
        }
        if self.working_directory.is_none() {
            return Err(invalid_config(
                "a process policy requires a fixed working directory so no child inherits the host working directory",
            ));
        }
        Ok(())
    }

    pub(crate) fn program_path(&self, program: &str) -> Option<&Path> {
        self.executables.get(program).map(PathBuf::as_path)
    }

    pub(crate) fn environment(&self) -> &BTreeMap<String, String> {
        &self.environment
    }
}

impl fmt::Debug for ProcessPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessPolicy")
            .field("limits", &self.limits)
            .field("programs", &self.allowed_programs())
            .field("working_directory", &self.working_directory)
            .field("environment_variables", &self.environment.len())
            .finish()
    }
}

fn validate_absolute_path(path: &Path, kind: &str, require_file_name: bool) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err(format!("the process {kind} path must not be empty"));
    }
    let Some(text) = path.to_str() else {
        return Err(format!("the process {kind} path must be valid UTF-8"));
    };
    if text
        .bytes()
        .any(|byte| byte == 0 || byte < 0x20 || byte == 0x7F)
    {
        return Err(format!(
            "the process {kind} path must not contain NUL or control bytes"
        ));
    }
    if !path.is_absolute() {
        return Err(format!("the process {kind} path must be absolute"));
    }
    if text
        .split(['/', '\\'])
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(format!(
            "the process {kind} path must not contain `.` or `..` components"
        ));
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {}
            Component::CurDir | Component::ParentDir => {
                return Err(format!(
                    "the process {kind} path must not contain `.` or `..` components"
                ));
            }
            Component::Normal(_) => has_normal = true,
        }
    }
    if require_file_name && !has_normal {
        return Err(format!(
            "the process {kind} path must name an executable file"
        ));
    }
    Ok(())
}

fn validate_environment_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_ENVIRONMENT_NAME_BYTES {
        return Err(format!(
            "a process environment variable name must be 1 to {MAX_ENVIRONMENT_NAME_BYTES} UTF-8 bytes"
        ));
    }
    let bytes = name.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return Err(
            "a process environment variable name must start with an ASCII letter or `_`".to_owned(),
        );
    }
    if !bytes
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(
            "a process environment variable name must contain only ASCII letters, digits and `_`"
                .to_owned(),
        );
    }
    Ok(())
}

fn validate_environment_value(value: &str) -> Result<(), String> {
    if value.len() > MAX_ENVIRONMENT_VALUE_BYTES {
        return Err(format!(
            "a process environment variable value must not exceed {MAX_ENVIRONMENT_VALUE_BYTES} UTF-8 bytes"
        ));
    }
    if value
        .bytes()
        .any(|byte| byte == 0 || byte < 0x20 || byte == 0x7F)
    {
        return Err(
            "a process environment variable value must not contain NUL or control bytes".to_owned(),
        );
    }
    Ok(())
}

fn invalid_config(message: impl Into<String>) -> ProcessError {
    ProcessError::new(ProcessErrorCode::InvalidConfig, message)
}
