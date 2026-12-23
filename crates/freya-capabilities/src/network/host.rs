//! Validated exact network host allowlist entries.
//!
//! A [`NetworkHost`] is a lowercase ASCII hostname without a scheme, port,
//! path or wildcard. Matching is exact: an allowlist entry for one host never
//! admits a subdomain, sibling host or broadened pattern. Host validation is
//! fail-closed, so an invalid host cannot become a network authority scope.

use std::fmt;

use super::error::{NetworkError, NetworkErrorCode};

const MAX_HOST_BYTES: usize = 253;
const MAX_LABEL_BYTES: usize = 63;

/// One exact lowercase network host.
///
/// The value matches the closed `capability/v1` `NetworkHost` rules one-to-one
/// and maps to the runtime `NetworkHost` at the host composition seam;
/// `freya-capabilities` stays independent of `freya-runtime`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NetworkHost(String);

impl NetworkHost {
    /// Maximum UTF-8 byte length of a network host.
    pub const MAX_HOST_BYTES: usize = MAX_HOST_BYTES;

    /// Maximum UTF-8 byte length of one DNS label.
    pub const MAX_LABEL_BYTES: usize = MAX_LABEL_BYTES;

    /// Creates a validated exact host allowlist entry.
    ///
    /// # Errors
    ///
    /// Returns [`NetworkErrorCode::InvalidHost`] when `host` is empty, longer
    /// than [`NetworkHost::MAX_HOST_BYTES`] bytes, uppercase, contains a
    /// scheme, port, path, wildcard, traversal or other unsupported character,
    /// or has an empty, overlong or hyphen-edged label.
    pub fn new(host: impl Into<String>) -> Result<Self, NetworkError> {
        let host = host.into();
        if !valid_host(&host) {
            return Err(NetworkError::new(
                NetworkErrorCode::InvalidHost,
                format!("`{host}` is not a valid lowercase exact network host"),
            ));
        }
        Ok(Self(host))
    }

    /// Returns the exact lowercase host.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NetworkHost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > NetworkHost::MAX_HOST_BYTES {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= NetworkHost::MAX_LABEL_BYTES
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    })
}
