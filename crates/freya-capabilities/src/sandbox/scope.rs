//! Host-approved resource scope requested for one sandbox access.

use super::error::{SandboxError, SandboxErrorCode};
use super::path::SandboxPath;
use super::policy::SandboxPolicy;
use crate::network::NetworkHost;
use crate::process::validate_program_name;

/// The exact host-approved resource scope requested for one sandbox access.
///
/// A scope names the programs, filesystem read/write scopes and exact network
/// hosts a host wants an access token to cover. Every entry must be present in
/// the host-configured [`SandboxPolicy`]; issuance fails closed instead of
/// widening the policy. At least one program key is required.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxScope {
    programs: Vec<String>,
    read_scopes: Vec<SandboxPath>,
    write_scopes: Vec<SandboxPath>,
    network_hosts: Vec<NetworkHost>,
}

impl SandboxScope {
    /// Creates a scope with at least one validated program key.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidRequest`] when the program set is
    /// empty, contains a duplicate or invalid program key, or exceeds
    /// [`SandboxPolicy::MAX_PROGRAMS`].
    pub fn new<I, S>(programs: I) -> Result<Self, SandboxError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut parsed: Vec<String> = Vec::new();
        for program in programs {
            let program = program.into();
            validate_program_name(&program)
                .map_err(|message| invalid_request(message.to_owned()))?;
            if parsed.iter().any(|existing| existing == &program) {
                return Err(invalid_request(format!(
                    "sandbox program `{program}` is duplicated in the scope"
                )));
            }
            if parsed.len() >= SandboxPolicy::MAX_PROGRAMS {
                return Err(invalid_request(format!(
                    "a sandbox scope may approve at most {} programs",
                    SandboxPolicy::MAX_PROGRAMS
                )));
            }
            parsed.push(program);
        }
        if parsed.is_empty() {
            return Err(invalid_request(
                "a sandbox scope requires at least one program key",
            ));
        }
        parsed.sort();
        Ok(Self {
            programs: parsed,
            read_scopes: Vec::new(),
            write_scopes: Vec::new(),
            network_hosts: Vec::new(),
        })
    }

    /// Adds one exact approved filesystem read scope.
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

    /// Adds one exact approved filesystem write scope.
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

    /// Adds one exact approved network host.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxErrorCode::InvalidRequest`] for a duplicate host or
    /// when the host count would exceed [`SandboxPolicy::MAX_NETWORK_HOSTS`].
    pub fn with_network_host(mut self, host: NetworkHost) -> Result<Self, SandboxError> {
        match self.network_hosts.binary_search(&host) {
            Ok(_) => {
                return Err(invalid_request(format!(
                    "sandbox network host `{host}` is duplicated in the scope"
                )));
            }
            Err(index) => {
                if self.network_hosts.len() >= SandboxPolicy::MAX_NETWORK_HOSTS {
                    return Err(invalid_request(format!(
                        "a sandbox scope may approve at most {} network hosts",
                        SandboxPolicy::MAX_NETWORK_HOSTS
                    )));
                }
                self.network_hosts.insert(index, host);
            }
        }
        Ok(self)
    }

    /// Returns the approved program keys in stable sorted order.
    pub fn programs(&self) -> &[String] {
        &self.programs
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
}

fn insert_scope(
    scopes: &mut Vec<SandboxPath>,
    scope: SandboxPath,
    limit: usize,
    kind: &str,
) -> Result<(), SandboxError> {
    match scopes.binary_search(&scope) {
        Ok(_) => Err(invalid_request(format!(
            "sandbox {kind} scope `{scope}` is duplicated"
        ))),
        Err(index) => {
            if scopes.len() >= limit {
                return Err(invalid_request(format!(
                    "a sandbox scope may approve at most {limit} {kind} scopes"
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
