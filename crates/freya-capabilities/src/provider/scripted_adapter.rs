//! Deterministic provider adapter for tests and local composition.

use std::fmt;
use std::sync::Arc;

use purr_kit::inference::{Generator, ModelRef, Provider};
use purr_kit::Result;

use super::catalog::{BuiltProvider, ProviderAdapter};
use super::config::{validate_vendor_label, ProviderConfig};
use crate::scripted::ScriptedGenerator;

/// A deterministic provider adapter that answers through a real purr-kit
/// [`Generator`].
///
/// The adapter resolves a host selection model string to `vendor/model` and
/// builds a real purr-kit [`Provider`] from its injected generator. It is never
/// a default: a [`ProviderCatalog`](super::ProviderCatalog) only uses it when a
/// caller explicitly registers it, so production configuration without a real
/// adapter fails as unsupported instead of silently answering from a script.
pub struct ScriptedProviderAdapter {
    vendor: String,
    generator: Arc<dyn Generator>,
}

impl ScriptedProviderAdapter {
    /// Creates an adapter that resolves selection models under `vendor`.
    ///
    /// # Errors
    ///
    /// Returns [`purr_kit::ErrorKind::Invalid`] at `vendor` when `vendor` is
    /// empty, longer than 128 UTF-8 bytes, contains `/`, or contains bytes
    /// outside printable, non-whitespace ASCII.
    pub fn new(vendor: impl Into<String>, generator: Arc<dyn Generator>) -> Result<Self> {
        let vendor = vendor.into();
        validate_vendor_label(&vendor)?;
        Ok(Self { vendor, generator })
    }

    /// Creates an adapter from a deterministic [`ScriptedGenerator`].
    ///
    /// # Errors
    ///
    /// Returns [`purr_kit::ErrorKind::Invalid`] at `vendor` for the same vendor
    /// label rules as [`ScriptedProviderAdapter::new`].
    pub fn from_scripted(vendor: impl Into<String>, generator: ScriptedGenerator) -> Result<Self> {
        Self::new(vendor, Arc::new(generator))
    }

    /// Returns the purr-kit vendor label used to form model references.
    pub fn vendor(&self) -> &str {
        &self.vendor
    }
}

impl ProviderAdapter for ScriptedProviderAdapter {
    fn build(&self, config: &ProviderConfig) -> Result<BuiltProvider> {
        let model = ModelRef::new(format!("{}/{}", self.vendor, config.selection().model()))?;
        let provider = Provider::new(Arc::clone(&self.generator));
        Ok(BuiltProvider::new(provider, model))
    }
}

impl fmt::Debug for ScriptedProviderAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScriptedProviderAdapter")
            .field("vendor", &self.vendor)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_kit::{Error, ErrorKind};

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
    fn a_scripted_adapter_validates_its_vendor_label_and_resolves_the_model() {
        let generator = expect_ok(
            ScriptedGenerator::with_text("local.ollama/qwen2.5:7b", "answer"),
            "scripted generator",
        );
        for invalid in ["", "bad/vendor", "bad vendor", "bad\tvendor", "厂商"] {
            let error = expect_err(
                ScriptedProviderAdapter::from_scripted(
                    invalid,
                    expect_ok(
                        ScriptedGenerator::with_text("local/model", "unused"),
                        "invalid vendor generator",
                    ),
                ),
                "invalid vendor",
            );
            assert_eq!(error.kind, ErrorKind::Invalid);
            assert_eq!(error.field.as_deref(), Some("vendor"));
        }

        let adapter = expect_ok(
            ScriptedProviderAdapter::from_scripted("local.ollama", generator),
            "scripted adapter",
        );
        assert_eq!(adapter.vendor(), "local.ollama");
        assert!(!format!("{adapter:?}").is_empty());
        let selection = expect_ok(
            crate::ProviderSelection::new("local.ollama", "qwen2.5:7b"),
            "selection",
        );
        let config = crate::ProviderConfig::new(selection);
        let built = expect_ok(adapter.build(&config), "build scripted provider");
        assert_eq!(built.model().as_str(), "local.ollama/qwen2.5:7b");
        assert_eq!(built.model().vendor(), "local.ollama");
        assert_eq!(built.model().name(), "qwen2.5:7b");
        assert!(built
            .provider()
            .accepted_options(purr_kit::inference::Operation::Chat)
            .is_some());
    }
}
