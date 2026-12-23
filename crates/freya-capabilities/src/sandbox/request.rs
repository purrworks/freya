//! Sandbox execution requests and required enforcement selection.

use std::fmt;
use std::time::Duration;

use super::enforcement::SandboxEnforcement;
use super::error::{SandboxError, SandboxErrorCode};
use super::path::SandboxPath;
use super::policy::SandboxPolicy;
use crate::network::NetworkHost;
use crate::process::validate_program_name;

/// One validated sandbox operation request for a host-allowlisted program key.
///
/// A request names an allowlisted program key, literal arguments and the exact
/// filesystem read/write scopes and network hosts the operation needs. Every
/// requested resource must already be approved by the issued
/// [`SandboxAccess`](super::SandboxAccess); a request can only narrow that
/// scope and never widen it. Programs are bounded lowercase dot-separated
/// identifiers, so path separators and parent traversal cannot spell an
/// executable. Arguments are literal data: empty strings, control bytes and
/// parent traversal segments are rejected.
///
/// The required enforcement defaults to [`SandboxEnforcement::OsIsolation`] so
/// a caller that omits it fails closed when no OS-isolated backend is
/// configured instead of silently receiving the weaker host-policy boundary.
/// Selecting [`SandboxEnforcement::HostPolicyOnly`] is an explicit opt-in.
#[derive(Clone, PartialEq, Eq)]
pub struct SandboxRequest {
    program: String,
    args: Vec<String>,
    read_scopes: Vec<SandboxPath>,
    write_scopes: Vec<SandboxPath>,
    network_hosts: Vec<NetworkHost>,
    timeout: Option<Duration>,
    required_enforcement: SandboxEnforcement,
}

impl SandboxRequest {
    /// Creates a request for one allowlisted program key and literal arguments.
    ///
    /// The request requires [`SandboxEnforcement::OsIsolation`] until
    /// [`SandboxRequest::with_enforcement`] explicitly selects a weaker
    /// boundary.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidRequest`] when `program` is empty,
    /// too long or not a valid lowercase dot-separated program key, and
    /// [`SandboxErrorCode::ArgumentDenied`] when any argument is empty,
    /// contains a control character or includes a parent traversal segment.
    /// Argument count and total size limits are checked when the request
    /// executes.
    pub fn new<I, S>(program: impl Into<String>, args: I) -> Result<Self, SandboxError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let program = program.into();
        validate_program_name(&program)
            .map_err(|message| SandboxError::new(SandboxErrorCode::InvalidRequest, message))?;
        let mut parsed_args = Vec::new();
        for arg in args {
            let arg = arg.into();
            validate_argument(&arg)?;
            parsed_args.push(arg);
        }
        Ok(Self {
            program,
            args: parsed_args,
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            network_hosts: Vec::new(),
            timeout: None,
            required_enforcement: SandboxEnforcement::OsIsolation,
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

    /// Returns the requested exact filesystem read scopes in sorted order.
    pub fn read_scopes(&self) -> &[SandboxPath] {
        &self.read_scopes
    }

    /// Returns the requested exact filesystem write scopes in sorted order.
    pub fn write_scopes(&self) -> &[SandboxPath] {
        &self.write_scopes
    }

    /// Returns the requested exact network hosts in sorted order.
    pub fn network_hosts(&self) -> &[NetworkHost] {
        &self.network_hosts
    }

    /// Returns the explicitly selected timeout, when one was set.
    pub const fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Returns the confinement boundary this request requires.
    pub const fn required_enforcement(&self) -> SandboxEnforcement {
        self.required_enforcement
    }

    /// Adds one exact filesystem read scope required by this operation.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidRequest`] for a duplicate scope or
    /// when the scope count would exceed [`SandboxPolicy::MAX_READ_SCOPES`].
    pub fn with_read_scope(mut self, scope: SandboxPath) -> Result<Self, SandboxError> {
        insert_scope(
            &mut self.read_scopes,
            scope,
            SandboxPolicy::MAX_READ_SCOPES,
            "read",
        )?;
        Ok(self)
    }

    /// Adds one exact filesystem write scope required by this operation.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidRequest`] for a duplicate scope or
    /// when the scope count would exceed [`SandboxPolicy::MAX_WRITE_SCOPES`].
    pub fn with_write_scope(mut self, scope: SandboxPath) -> Result<Self, SandboxError> {
        insert_scope(
            &mut self.write_scopes,
            scope,
            SandboxPolicy::MAX_WRITE_SCOPES,
            "write",
        )?;
        Ok(self)
    }

    /// Adds one exact network host required by this operation.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidRequest`] for a duplicate host or
    /// when the host count would exceed [`SandboxPolicy::MAX_NETWORK_HOSTS`].
    pub fn with_network_host(mut self, host: NetworkHost) -> Result<Self, SandboxError> {
        match self.network_hosts.binary_search(&host) {
            Ok(_) => {
                return Err(invalid_request(format!(
                    "sandbox network host `{host}` is duplicated in the request"
                )));
            }
            Err(index) => {
                if self.network_hosts.len() >= SandboxPolicy::MAX_NETWORK_HOSTS {
                    return Err(invalid_request(format!(
                        "a sandbox request may name at most {} network hosts",
                        SandboxPolicy::MAX_NETWORK_HOSTS
                    )));
                }
                self.network_hosts.insert(index, host);
            }
        }
        Ok(self)
    }

    /// Selects an explicit positive sandbox timeout.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidRequest`] when `timeout` is zero.
    /// Whether the timeout is within the adapter's configured maximum is
    /// checked when the request executes.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, SandboxError> {
        if timeout.is_zero() {
            return Err(invalid_request(
                "a sandbox timeout of zero refuses every call",
            ));
        }
        self.timeout = Some(timeout);
        Ok(self)
    }

    /// Selects the required sandbox enforcement boundary for this request.
    pub fn with_enforcement(mut self, enforcement: SandboxEnforcement) -> Self {
        self.required_enforcement = enforcement;
        self
    }
}

impl fmt::Debug for SandboxRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SandboxRequest")
            .field("program", &self.program)
            .field("argument_count", &self.args.len())
            .field("read_scope_count", &self.read_scopes.len())
            .field("write_scope_count", &self.write_scopes.len())
            .field("network_host_count", &self.network_hosts.len())
            .field("timeout", &self.timeout)
            .field("required_enforcement", &self.required_enforcement)
            .finish()
    }
}

fn validate_argument(arg: &str) -> Result<(), SandboxError> {
    if arg.is_empty() {
        return Err(argument_denied("sandbox arguments must not be empty"));
    }
    if arg.chars().any(char::is_control) {
        return Err(argument_denied(
            "sandbox arguments must not contain control characters",
        ));
    }
    if arg.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(argument_denied(
            "sandbox arguments must not contain parent path traversal segments",
        ));
    }
    Ok(())
}

fn insert_scope(
    scopes: &mut Vec<SandboxPath>,
    scope: SandboxPath,
    limit: usize,
    kind: &str,
) -> Result<(), SandboxError> {
    match scopes.binary_search(&scope) {
        Ok(_) => Err(invalid_request(format!(
            "sandbox {kind} scope `{scope}` is duplicated in the request"
        ))),
        Err(index) => {
            if scopes.len() >= limit {
                return Err(invalid_request(format!(
                    "a sandbox request may name at most {limit} {kind} scopes"
                )));
            }
            scopes.insert(index, scope);
            Ok(())
        }
    }
}

fn invalid_request(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::InvalidRequest, message)
}

fn argument_denied(message: impl Into<String>) -> SandboxError {
    SandboxError::new(SandboxErrorCode::ArgumentDenied, message)
}
