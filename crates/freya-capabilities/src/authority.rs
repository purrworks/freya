//! Shared host-issued capability identity validation for network, process,
//! sandbox and local search authority values.
//!
//! App package and app instance identities follow the same bounded rule used
//! by the storage adapter: dot-separated lowercase ASCII segments of letters,
//! digits, `_` or `-`, each starting and ending with a letter or digit. Local
//! search collection and document identifiers use the same closed grammar with
//! their own byte bounds. The network, process, sandbox and search adapters map
//! an [`IdentityError`] into their own structured error code, so every
//! capability family keeps a stable spelling while sharing one identity
//! contract.

use std::fmt;

const MAX_APP_ID_BYTES: usize = 256;
const MAX_INSTANCE_ID_BYTES: usize = 256;

/// A rejected app package or app instance identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdentityError {
    kind: &'static str,
    message: String,
}

impl fmt::Display for IdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "the {} {}", self.kind, self.message)
    }
}

/// Validates an app package identity.
pub(crate) fn validate_app_id(value: &str) -> Result<(), IdentityError> {
    validate_identifier("app id", value, MAX_APP_ID_BYTES)
}

/// Validates an app instance identity.
pub(crate) fn validate_instance_id(value: &str) -> Result<(), IdentityError> {
    validate_identifier("app instance id", value, MAX_INSTANCE_ID_BYTES)
}

/// Validates one bounded dot-separated capability identifier with a stable
/// kind label for diagnostics.
pub(crate) fn validate_identifier(
    kind: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), IdentityError> {
    if value.is_empty() || value.len() > max_bytes {
        return Err(IdentityError {
            kind,
            message: format!("must be 1 to {max_bytes} UTF-8 bytes"),
        });
    }
    let valid = value.split('.').all(|segment| {
        if segment.is_empty() {
            return false;
        }
        let bytes = segment.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        is_identity_edge(first)
            && is_identity_edge(last)
            && bytes.iter().all(|&byte| is_identity_body(byte))
    });
    if !valid {
        return Err(IdentityError {
            kind,
            message: "must be dot-separated lowercase ASCII segments of letters, digits, `_` or `-`, each starting and ending with a letter or digit".to_owned(),
        });
    }
    Ok(())
}

const fn is_identity_edge(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

const fn is_identity_body(byte: u8) -> bool {
    is_identity_edge(byte) || byte == b'_' || byte == b'-'
}
