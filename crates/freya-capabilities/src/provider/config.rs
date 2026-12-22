//! Generic host provider selection and call-deadline configuration.
//!
//! These types mirror the host-owned `profile/v1` provider/model reference
//! without depending on `freya-runtime`: a composition root maps a profile's
//! provider id and opaque model string into [`ProviderSelection`] and adds any
//! requested deadlines through [`ProviderConfig`]. They carry no credential,
//! endpoint URL, vendor SDK or transport setting.

use std::time::Duration;

use purr_kit::{Error, Result};

const MAX_PROVIDER_ID_BYTES: usize = 128;
const MAX_MODEL_ID_BYTES: usize = 256;
const MAX_VENDOR_BYTES: usize = 128;

/// A validated host-side provider and model selection.
///
/// The provider id is a lowercase dot-separated ASCII identifier up to
/// [`ProviderSelection::MAX_PROVIDER_BYTES`] bytes. The model string is an
/// opaque vendor model name up to [`ProviderSelection::MAX_MODEL_BYTES`]
/// printable, non-whitespace ASCII bytes and may contain `/` (for example
/// `meta-llama/Llama-3.1-8B-Instruct`). Neither field carries credentials,
/// URLs or vendor SDK types.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderSelection {
    provider: String,
    model: String,
}

impl ProviderSelection {
    /// Maximum UTF-8 byte length of a provider identifier.
    pub const MAX_PROVIDER_BYTES: usize = MAX_PROVIDER_ID_BYTES;

    /// Maximum UTF-8 byte length of a vendor model string.
    pub const MAX_MODEL_BYTES: usize = MAX_MODEL_ID_BYTES;

    /// Creates a validated provider and model selection.
    ///
    /// # Errors
    ///
    /// Returns [`purr_kit::ErrorKind::Invalid`] at `provider` when the provider
    /// id is malformed or too long, and at `model` when the model string is
    /// empty, too long or contains whitespace, control or non-ASCII bytes.
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Result<Self> {
        let provider = provider.into();
        let model = model.into();
        validate_provider_id(&provider)?;
        validate_model_id(&model)?;
        Ok(Self { provider, model })
    }

    /// Returns the configured provider identifier.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Returns the opaque vendor model string.
    pub fn model(&self) -> &str {
        &self.model
    }
}

/// Host-owned configuration for building one configured model provider.
///
/// Pairs a [`ProviderSelection`] with optional per-call deadlines. It carries
/// no credential, endpoint URL or transport setting: a
/// [`ProviderAdapter`](super::ProviderAdapter) owns those, and an adapter that
/// enforces deadlines maps these bounds onto its driver configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderConfig {
    selection: ProviderSelection,
    request_timeout: Option<Duration>,
    stream_idle_timeout: Option<Duration>,
}

impl ProviderConfig {
    /// Creates a configuration with no explicit deadline overrides.
    pub fn new(selection: ProviderSelection) -> Self {
        Self {
            selection,
            request_timeout: None,
            stream_idle_timeout: None,
        }
    }

    /// Returns the selected configured provider and model reference.
    pub fn selection(&self) -> &ProviderSelection {
        &self.selection
    }

    /// Returns the requested whole-call deadline, when configured.
    pub fn request_timeout(&self) -> Option<Duration> {
        self.request_timeout
    }

    /// Returns the requested stream idle deadline, when configured.
    pub fn stream_idle_timeout(&self) -> Option<Duration> {
        self.stream_idle_timeout
    }

    /// Returns whether any call deadline is requested.
    pub fn has_timeouts(&self) -> bool {
        self.request_timeout.is_some() || self.stream_idle_timeout.is_some()
    }

    /// Sets the whole-call deadline, rejecting a zero duration.
    ///
    /// # Errors
    ///
    /// Returns [`purr_kit::ErrorKind::Invalid`] at `timeout` when `timeout` is
    /// zero, because a zero deadline refuses every call and a zero value is
    /// never a meaningful bound.
    pub fn with_request_timeout(mut self, timeout: Duration) -> Result<Self> {
        validate_timeout("timeout", timeout)?;
        self.request_timeout = Some(timeout);
        Ok(self)
    }

    /// Sets the stream idle deadline, rejecting a zero duration.
    ///
    /// # Errors
    ///
    /// Returns [`purr_kit::ErrorKind::Invalid`] at `stream_idle_timeout` when
    /// `timeout` is zero.
    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Result<Self> {
        validate_timeout("stream_idle_timeout", timeout)?;
        self.stream_idle_timeout = Some(timeout);
        Ok(self)
    }
}

pub(crate) fn validate_provider_id(provider: &str) -> Result<()> {
    if provider.is_empty() || provider.len() > MAX_PROVIDER_ID_BYTES {
        return Err(Error::invalid(format!(
            "provider id must be 1 to {MAX_PROVIDER_ID_BYTES} UTF-8 bytes"
        ))
        .at("provider"));
    }
    let valid = provider.split('.').all(|segment| {
        if segment.is_empty() {
            return false;
        }
        let bytes = segment.as_bytes();
        is_identifier_edge(bytes[0])
            && is_identifier_edge(bytes[bytes.len() - 1])
            && bytes.iter().all(|&byte| is_identifier_body(byte))
    });
    if !valid {
        return Err(Error::invalid(
            "provider id must be dot-separated lowercase ASCII segments of letters, digits, `_` or `-`, each starting and ending with a letter or digit",
        )
        .at("provider"));
    }
    Ok(())
}

fn validate_model_id(model: &str) -> Result<()> {
    if model.is_empty() || model.len() > MAX_MODEL_ID_BYTES {
        return Err(Error::invalid(format!(
            "model id must be 1 to {MAX_MODEL_ID_BYTES} UTF-8 bytes"
        ))
        .at("model"));
    }
    if !model.bytes().all(|byte| (0x21..=0x7E).contains(&byte)) {
        return Err(Error::invalid(
            "model id must contain only printable non-whitespace ASCII characters",
        )
        .at("model"));
    }
    Ok(())
}

pub(crate) fn validate_vendor_label(vendor: &str) -> Result<()> {
    if vendor.is_empty() || vendor.len() > MAX_VENDOR_BYTES {
        return Err(Error::invalid(format!(
            "vendor label must be 1 to {MAX_VENDOR_BYTES} UTF-8 bytes"
        ))
        .at("vendor"));
    }
    if vendor.contains('/') {
        return Err(Error::invalid(
            "vendor label cannot contain `/`, it is the first half of a model reference",
        )
        .at("vendor"));
    }
    if !vendor.bytes().all(|byte| (0x21..=0x7E).contains(&byte)) {
        return Err(Error::invalid(
            "vendor label must contain only printable non-whitespace ASCII characters",
        )
        .at("vendor"));
    }
    Ok(())
}

fn validate_timeout(field: &str, timeout: Duration) -> Result<()> {
    if timeout.is_zero() {
        return Err(Error::invalid("a provider deadline of zero refuses every call").at(field));
    }
    Ok(())
}

const fn is_identifier_edge(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

const fn is_identifier_body(byte: u8) -> bool {
    is_identifier_edge(byte) || byte == b'_' || byte == b'-'
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_kit::ErrorKind;

    fn expect_ok<T>(result: Result<T>, context: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{context}: {error}"),
        }
    }

    fn expect_err<T>(result: Result<T>, context: &str) -> Error {
        match result {
            Ok(_) => panic!("{context}: expected an error"),
            Err(error) => error,
        }
    }

    #[test]
    fn a_selection_validates_provider_and_model_bounds() {
        let selection = expect_ok(
            ProviderSelection::new("local.ollama", "meta-llama/Llama-3.1-8B-Instruct"),
            "valid selection",
        );
        assert_eq!(selection.provider(), "local.ollama");
        assert_eq!(selection.model(), "meta-llama/Llama-3.1-8B-Instruct");
        assert_eq!(
            selection.clone(),
            expect_ok(
                ProviderSelection::new("local.ollama", "meta-llama/Llama-3.1-8B-Instruct"),
                "cloned selection"
            )
        );

        let overlong_provider = "p".repeat(ProviderSelection::MAX_PROVIDER_BYTES + 1);
        for invalid in [
            String::new(),
            "Local".to_owned(),
            "vendor/provider".to_owned(),
            "empty..segment".to_owned(),
            "-leading".to_owned(),
            "trailing-".to_owned(),
            "provider name".to_owned(),
            overlong_provider,
        ] {
            let error = expect_err(ProviderSelection::new(invalid, "model"), "invalid provider");
            assert_eq!(error.kind, ErrorKind::Invalid);
            assert_eq!(error.field.as_deref(), Some("provider"));
            assert!(!error.message.is_empty());
        }

        let overlong_model = "m".repeat(ProviderSelection::MAX_MODEL_BYTES + 1);
        for invalid in [
            String::new(),
            "model name".to_owned(),
            "model\tname".to_owned(),
            "模型".to_owned(),
            overlong_model,
        ] {
            let error = expect_err(ProviderSelection::new("local", invalid), "invalid model");
            assert_eq!(error.kind, ErrorKind::Invalid);
            assert_eq!(error.field.as_deref(), Some("model"));
            assert!(!error.message.is_empty());
        }
    }

    #[test]
    fn a_provider_config_stores_deadlines_and_rejects_zero() {
        let selection = expect_ok(
            ProviderSelection::new("local", "qwen2.5:7b"),
            "valid selection",
        );
        let base = ProviderConfig::new(selection.clone());
        assert_eq!(base.selection(), &selection);
        assert_eq!(base.request_timeout(), None);
        assert_eq!(base.stream_idle_timeout(), None);
        assert!(!base.has_timeouts());

        let configured = expect_ok(
            base.clone().with_request_timeout(Duration::from_secs(5)),
            "request timeout",
        );
        assert_eq!(configured.request_timeout(), Some(Duration::from_secs(5)));
        assert!(configured.has_timeouts());
        let configured = expect_ok(
            configured.with_stream_idle_timeout(Duration::from_millis(250)),
            "stream idle timeout",
        );
        assert_eq!(
            configured.stream_idle_timeout(),
            Some(Duration::from_millis(250))
        );

        let error = expect_err(
            base.clone().with_request_timeout(Duration::ZERO),
            "zero request timeout",
        );
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert_eq!(error.field.as_deref(), Some("timeout"));
        let error = expect_err(
            base.with_stream_idle_timeout(Duration::ZERO),
            "zero stream timeout",
        );
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert_eq!(error.field.as_deref(), Some("stream_idle_timeout"));
    }

    #[test]
    fn a_vendor_label_is_one_non_empty_token_without_a_separator() {
        assert!(validate_vendor_label("local.ollama").is_ok());
        for invalid in ["", "bad/vendor", "bad vendor", "bad\tvendor", "厂商"] {
            let error = match validate_vendor_label(invalid) {
                Ok(()) => panic!("vendor {invalid:?} must be rejected"),
                Err(error) => error,
            };
            assert_eq!(error.kind, ErrorKind::Invalid);
            assert_eq!(error.field.as_deref(), Some("vendor"));
        }
        let overlong = "v".repeat(MAX_VENDOR_BYTES + 1);
        let error = match validate_vendor_label(&overlong) {
            Ok(()) => panic!("overlong vendor must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert_eq!(error.field.as_deref(), Some("vendor"));
    }
}
