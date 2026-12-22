//! Provider adapter registry and selection resolution.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use purr_kit::inference::{ModelRef, Provider};
use purr_kit::{Error, ErrorKind, Result};

use super::config::{validate_provider_id, ProviderConfig};
use super::control::ProviderCallControl;
use super::guard::guard_provider;

/// The result of one [`ProviderAdapter`] build: a purr-kit provider and the
/// model reference resolved from the host selection.
#[derive(Clone, Debug)]
pub struct BuiltProvider {
    provider: Provider,
    model: ModelRef,
}

impl BuiltProvider {
    /// Pairs a purr-kit provider with its resolved model reference.
    pub fn new(provider: Provider, model: ModelRef) -> Self {
        Self { provider, model }
    }

    /// Returns the built purr-kit provider.
    pub fn provider(&self) -> &Provider {
        &self.provider
    }

    /// Returns the model reference resolved for the host selection.
    pub fn model(&self) -> &ModelRef {
        &self.model
    }

    /// Consumes the build output into its provider and resolved model reference.
    pub fn into_parts(self) -> (Provider, ModelRef) {
        (self.provider, self.model)
    }
}

/// A host-configured inference backend that builds a purr-kit provider.
///
/// An adapter owns its credential, endpoint and transport settings; none of
/// those appear in [`ProviderConfig`]. A real network driver is deferred until
/// its purr-kit vendor feature and transport dependency are approved. The
/// deterministic [`ScriptedProviderAdapter`](super::ScriptedProviderAdapter)
/// must be registered explicitly and is never a default fallback.
///
/// # Errors
///
/// [`ProviderAdapter::build`] returns purr-kit's structured [`Error`] unchanged:
/// an adapter that does not serve the selected model reports
/// [`ErrorKind::UnknownModel`] at `model`, configuration it cannot satisfy
/// reports [`ErrorKind::Unsupported`] or [`ErrorKind::Invalid`], and a backend
/// failure keeps its driver-specific kind.
pub trait ProviderAdapter: Send + Sync {
    /// Whether the built provider enforces configured request and stream idle
    /// deadlines itself.
    ///
    /// A driver backed by a network transport enforces deadlines in that
    /// transport and returns `true`. A backend that returns `false` cannot
    /// enforce them; a configuration requesting a deadline then requires a
    /// [`ProviderTimer`](super::ProviderTimer) in the catalog's
    /// [`ProviderCallControl`] and fails resolution rather than ignoring the
    /// bound.
    fn enforces_timeouts(&self) -> bool {
        false
    }

    /// Builds a provider and resolves the selected model for `config`.
    ///
    /// # Errors
    ///
    /// Returns a structured purr-kit [`Error`] when this adapter cannot build
    /// the requested provider or does not serve the selected model.
    fn build(&self, config: &ProviderConfig) -> Result<BuiltProvider>;
}

/// One provider resolved from a host selection.
///
/// Carries the stable configured provider id, the resolved purr-kit model
/// reference, the real [`Provider`] ready for injection into a runtime and the
/// configured deadline bounds. It contains no credential, endpoint, Lua state
/// or frontend type.
#[derive(Clone, Debug)]
pub struct ConfiguredProvider {
    provider_id: String,
    model: ModelRef,
    provider: Provider,
    request_timeout: Option<Duration>,
    stream_idle_timeout: Option<Duration>,
}

impl ConfiguredProvider {
    /// Returns the configured provider identifier this provider was resolved from.
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// Returns the purr-kit model reference resolved for the selection.
    pub fn model(&self) -> &ModelRef {
        &self.model
    }

    /// Returns the real purr-kit provider ready for runtime injection.
    pub fn provider(&self) -> &Provider {
        &self.provider
    }

    /// Returns the whole-call deadline configured for this provider, when any.
    pub fn request_timeout(&self) -> Option<Duration> {
        self.request_timeout
    }

    /// Returns the stream idle deadline configured for this provider, when any.
    pub fn stream_idle_timeout(&self) -> Option<Duration> {
        self.stream_idle_timeout
    }

    /// Consumes the configured provider into the purr-kit [`Provider`] a
    /// runtime accepts through `Runtime::new`.
    pub fn into_provider(self) -> Provider {
        self.provider
    }
}

/// Registry of configured provider adapters that resolves host selections into
/// purr-kit providers.
///
/// The catalog starts empty: [`ProviderCatalog::default`] has no adapters and
/// resolves every selection as [`ErrorKind::Unsupported`] at `provider`. There
/// is no fallback to the scripted generator or any fabricated provider.
#[derive(Clone, Default)]
pub struct ProviderCatalog {
    adapters: BTreeMap<String, Arc<dyn ProviderAdapter>>,
    control: ProviderCallControl,
}

impl ProviderCatalog {
    /// Creates an empty catalog with no call controls.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the host call controls applied to resolved providers.
    pub fn with_call_control(mut self, control: ProviderCallControl) -> Self {
        self.control = control;
        self
    }

    /// Registers an adapter under a validated provider identifier.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::Invalid`] at `provider` when `provider_id` is
    /// malformed or too long, and [`ErrorKind::Conflict`] at `provider` when
    /// the identifier is already registered.
    pub fn register(
        &mut self,
        provider_id: impl Into<String>,
        adapter: Arc<dyn ProviderAdapter>,
    ) -> Result<()> {
        let provider_id = provider_id.into();
        validate_provider_id(&provider_id)?;
        if self.adapters.contains_key(&provider_id) {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!("provider id {provider_id:?} is already registered"),
            )
            .at("provider"));
        }
        let _previous = self.adapters.insert(provider_id, adapter);
        Ok(())
    }

    /// Returns the registered provider identifiers in stable order.
    pub fn provider_ids(&self) -> Vec<&str> {
        self.adapters.keys().map(String::as_str).collect()
    }

    /// Returns whether no provider adapter is registered.
    pub fn is_empty(&self) -> bool {
        self.adapters.is_empty()
    }

    /// Resolves a host configuration into a real purr-kit provider.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::Unsupported`] at `provider` when no adapter is
    /// registered for the selected provider id, [`ErrorKind::Unsupported`] at
    /// `timeout` when a deadline is configured for an adapter that cannot
    /// enforce it and the catalog has no [`ProviderTimer`](super::ProviderTimer),
    /// or any structured error the adapter's
    /// [`ProviderAdapter::build`] returns unchanged.
    pub fn resolve(&self, config: &ProviderConfig) -> Result<ConfiguredProvider> {
        let selection = config.selection();
        let adapter = self.adapters.get(selection.provider()).ok_or_else(|| {
            let message = if self.adapters.is_empty() {
                format!(
                    "no model provider adapter is configured for provider {:?}",
                    selection.provider()
                )
            } else {
                format!(
                    "no model provider adapter is registered for provider {:?}",
                    selection.provider()
                )
            };
            Error::new(ErrorKind::Unsupported, message).at("provider")
        })?;

        let (guarded_request_timeout, guarded_stream_idle_timeout, timer) = if adapter
            .enforces_timeouts()
        {
            (None, None, None)
        } else if config.has_timeouts() {
            let timer = match self.control.timer_handle() {
                Some(timer) => Arc::clone(timer),
                None => {
                    let message = format!(
                        "provider adapter for {:?} cannot enforce a configured deadline without a provider timer",
                        selection.provider()
                    );
                    return Err(Error::new(ErrorKind::Unsupported, message).at("timeout"));
                }
            };
            (
                config.request_timeout(),
                config.stream_idle_timeout(),
                Some(timer),
            )
        } else {
            (None, None, None)
        };

        let built = adapter.build(config)?;
        let (provider, model) = built.into_parts();
        let provider = guard_provider(
            provider,
            guarded_request_timeout,
            guarded_stream_idle_timeout,
            timer,
            self.control.cancellation().cloned(),
        )?;
        Ok(ConfiguredProvider {
            provider_id: selection.provider().to_owned(),
            model,
            provider,
            request_timeout: config.request_timeout(),
            stream_idle_timeout: config.stream_idle_timeout(),
        })
    }
}

impl fmt::Debug for ProviderCatalog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderCatalog")
            .field("providers", &self.provider_ids())
            .field("control", &self.control)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{block_on, ManualTimer};
    use crate::{ProviderSelection, ProviderTimer, ScriptedGenerator, ScriptedProviderAdapter};
    use purr_kit::inference::{Generator, ModelRequest, Operation};
    use purr_kit::message::Message;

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

    fn selection(provider: &str, model: &str) -> ProviderSelection {
        expect_ok(
            ProviderSelection::new(provider, model),
            "valid provider selection",
        )
    }

    fn model_ref(value: &str) -> ModelRef {
        expect_ok(ModelRef::new(value), "valid model reference")
    }

    struct PrebuiltAdapter {
        built: BuiltProvider,
        enforces_timeouts: bool,
    }

    impl ProviderAdapter for PrebuiltAdapter {
        fn enforces_timeouts(&self) -> bool {
            self.enforces_timeouts
        }

        fn build(&self, _config: &ProviderConfig) -> Result<BuiltProvider> {
            Ok(self.built.clone())
        }
    }

    struct RefusingAdapter {
        kind: ErrorKind,
        field: &'static str,
        message: &'static str,
    }

    impl ProviderAdapter for RefusingAdapter {
        fn build(&self, _config: &ProviderConfig) -> Result<BuiltProvider> {
            Err(Error::new(self.kind, self.message).at(self.field))
        }
    }

    #[test]
    fn the_default_catalog_is_empty_and_refuses_every_selection() {
        let catalog = ProviderCatalog::default();
        assert!(catalog.is_empty());
        assert_eq!(catalog.provider_ids(), Vec::<&str>::new());
        let config = ProviderConfig::new(selection("scripted", "model"));
        let error = expect_err(catalog.resolve(&config), "default catalog resolution");
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert_eq!(error.field.as_deref(), Some("provider"));
        assert!(
            error
                .message
                .contains("no model provider adapter is configured"),
            "{error:?}"
        );
        assert!(!format!("{catalog:?}").is_empty());
    }

    #[test]
    fn registering_adapters_validates_ids_and_rejects_duplicates() {
        let generator = Arc::new(expect_ok(
            ScriptedGenerator::with_text("local/model", "unused"),
            "scripted generator",
        ));
        let adapter: Arc<dyn ProviderAdapter> = Arc::new(expect_ok(
            ScriptedProviderAdapter::new("local", generator),
            "scripted adapter",
        ));
        let mut catalog = ProviderCatalog::new();

        for invalid in ["", "Local", "vendor/provider", "empty..segment"] {
            let error = expect_err(
                catalog.register(invalid, Arc::clone(&adapter)),
                "invalid provider id",
            );
            assert_eq!(error.kind, ErrorKind::Invalid);
            assert_eq!(error.field.as_deref(), Some("provider"));
        }
        assert!(catalog.is_empty());

        expect_ok(
            catalog.register("zeta", Arc::clone(&adapter)),
            "register zeta",
        );
        expect_ok(
            catalog.register("alpha", Arc::clone(&adapter)),
            "register alpha",
        );
        assert_eq!(catalog.provider_ids(), vec!["alpha", "zeta"]);

        let error = expect_err(
            catalog.register("alpha", Arc::clone(&adapter)),
            "duplicate registration",
        );
        assert_eq!(error.kind, ErrorKind::Conflict);
        assert_eq!(error.field.as_deref(), Some("provider"));
        assert!(error.message.contains("alpha"), "{error:?}");
        assert_eq!(catalog.provider_ids(), vec!["alpha", "zeta"]);
    }

    #[test]
    fn an_unknown_provider_is_rejected_as_unsupported_without_touching_other_adapters() {
        let generator = Arc::new(expect_ok(
            ScriptedGenerator::with_text("local/model", "unused"),
            "scripted generator",
        ));
        let adapter = expect_ok(
            ScriptedProviderAdapter::new("local", Arc::clone(&generator) as Arc<dyn Generator>),
            "scripted adapter",
        );
        let mut catalog = ProviderCatalog::new();
        expect_ok(
            catalog.register("local", Arc::new(adapter)),
            "register local",
        );

        let error = expect_err(
            catalog.resolve(&ProviderConfig::new(selection("other", "model"))),
            "unknown provider",
        );
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert_eq!(error.field.as_deref(), Some("provider"));
        assert!(error.message.contains("other"), "{error:?}");
        assert_eq!(generator.request_count(), 0);
    }

    #[test]
    fn resolving_a_selection_returns_a_real_provider_and_resolved_model_reference() {
        let generator = Arc::new(expect_ok(
            ScriptedGenerator::with_text("local/qwen2.5:7b", "selected answer"),
            "scripted generator",
        ));
        let adapter = expect_ok(
            ScriptedProviderAdapter::new("local", Arc::clone(&generator) as Arc<dyn Generator>),
            "scripted adapter",
        );
        let mut catalog = ProviderCatalog::new();
        expect_ok(
            catalog.register("local.ollama", Arc::new(adapter)),
            "register local.ollama",
        );

        let configured = expect_ok(
            catalog.resolve(&ProviderConfig::new(selection(
                "local.ollama",
                "qwen2.5:7b",
            ))),
            "resolve local.ollama/qwen2.5:7b",
        );
        assert_eq!(configured.provider_id(), "local.ollama");
        assert_eq!(configured.model().as_str(), "local/qwen2.5:7b");
        assert_eq!(configured.model().vendor(), "local");
        assert_eq!(configured.model().name(), "qwen2.5:7b");
        assert_eq!(configured.request_timeout(), None);
        assert_eq!(configured.stream_idle_timeout(), None);
        assert!(!format!("{configured:?}").contains("credential"));

        let model = configured.model().clone();
        let request = ModelRequest {
            messages: vec![Message::user("hello")].into(),
            ..ModelRequest::default()
        };
        let response = expect_ok(
            block_on(configured.provider().generate(&model, request)),
            "configured provider generation",
        );
        assert_eq!(response.message.content.as_text(), "selected answer");
        assert_eq!(response.model, model);
        assert_eq!(generator.models(), vec![model.clone()]);
        assert_eq!(generator.request_count(), 1);

        let provider = configured.clone().into_provider();
        let stream = expect_ok(
            block_on(provider.generate_stream(&model, ModelRequest::default())),
            "configured provider stream",
        );
        assert!(provider.accepted_options(Operation::Chat).is_some());
        drop(stream);
    }

    #[test]
    fn a_model_with_a_vendor_separator_keeps_the_vendor_half_separate() {
        let generator = Arc::new(expect_ok(
            ScriptedGenerator::with_text("together/meta-llama/Llama-3.1-8B-Instruct", "answer"),
            "scripted generator",
        ));
        let adapter = expect_ok(
            ScriptedProviderAdapter::new("together", generator),
            "scripted adapter",
        );
        let mut catalog = ProviderCatalog::new();
        expect_ok(
            catalog.register("together", Arc::new(adapter)),
            "register together",
        );

        let configured = expect_ok(
            catalog.resolve(&ProviderConfig::new(selection(
                "together",
                "meta-llama/Llama-3.1-8B-Instruct",
            ))),
            "resolve together model",
        );
        assert_eq!(
            configured.model().as_str(),
            "together/meta-llama/Llama-3.1-8B-Instruct"
        );
        assert_eq!(configured.model().vendor(), "together");
        assert_eq!(
            configured.model().name(),
            "meta-llama/Llama-3.1-8B-Instruct"
        );
    }

    #[test]
    fn an_adapter_error_keeps_its_kind_field_and_message() {
        let mut catalog = ProviderCatalog::new();
        let adapter: Arc<dyn ProviderAdapter> = Arc::new(RefusingAdapter {
            kind: ErrorKind::UnknownModel,
            field: "model",
            message: "this backend does not serve that model",
        });
        expect_ok(catalog.register("limited", adapter), "register limited");

        let error = expect_err(
            catalog.resolve(&ProviderConfig::new(selection("limited", "missing"))),
            "refused model",
        );
        assert_eq!(error.kind, ErrorKind::UnknownModel);
        assert_eq!(error.field.as_deref(), Some("model"));
        assert_eq!(error.message, "this backend does not serve that model");
        assert_eq!(error.retry_after_millis, None);
    }

    #[test]
    fn a_deadline_requires_either_an_enforcing_adapter_or_a_catalog_timer() {
        let generator = Arc::new(expect_ok(
            ScriptedGenerator::with_text("local/model", "answer"),
            "scripted generator",
        ));
        let scripted = expect_ok(
            ScriptedProviderAdapter::new("local", generator),
            "scripted adapter",
        );
        let mut catalog = ProviderCatalog::new();
        expect_ok(
            catalog.register("local", Arc::new(scripted)),
            "register scripted",
        );

        let config = expect_ok(
            ProviderConfig::new(selection("local", "model"))
                .with_request_timeout(Duration::from_millis(50)),
            "request timeout config",
        );
        let error = expect_err(catalog.resolve(&config), "scripted deadline without timer");
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert_eq!(error.field.as_deref(), Some("timeout"));

        let timer = Arc::new(ManualTimer::new());
        let catalog = catalog.with_call_control(
            ProviderCallControl::new().with_timer(Arc::clone(&timer) as Arc<dyn ProviderTimer>),
        );
        let configured = expect_ok(catalog.resolve(&config), "scripted deadline with timer");
        assert_eq!(
            configured.request_timeout(),
            Some(Duration::from_millis(50))
        );
        let model = model_ref("local/model");
        let response = expect_ok(
            block_on(
                configured
                    .provider()
                    .generate(&model, ModelRequest::default()),
            ),
            "call without firing timer",
        );
        assert_eq!(response.message.content.as_text(), "answer");

        let generator = Arc::new(expect_ok(
            ScriptedGenerator::with_text("local/model", "answer"),
            "enforcing generator",
        ));
        let built = BuiltProvider::new(
            Provider::new(Arc::clone(&generator) as Arc<dyn Generator>),
            model.clone(),
        );
        let mut enforcing = ProviderCatalog::new();
        expect_ok(
            enforcing.register(
                "local",
                Arc::new(PrebuiltAdapter {
                    built,
                    enforces_timeouts: true,
                }),
            ),
            "register enforcing adapter",
        );
        let configured = expect_ok(enforcing.resolve(&config), "enforcing adapter");
        assert_eq!(
            configured.request_timeout(),
            Some(Duration::from_millis(50))
        );
        let response = expect_ok(
            block_on(
                configured
                    .provider()
                    .generate(&model, ModelRequest::default()),
            ),
            "enforcing provider call",
        );
        assert_eq!(response.message.content.as_text(), "answer");
    }
}
