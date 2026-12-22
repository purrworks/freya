//! Call guards applied uniformly after a provider adapter builds a backend.
//!
//! The guards enforce host cancellation and, when the adapter cannot enforce
//! deadlines itself, request and stream idle timeouts. They only ever add a
//! missing bound: an inner provider error is returned unchanged so its
//! [`ErrorKind`](purr_kit::ErrorKind), field, message and retry delay survive.

use std::future::Future;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use freya_kernel::Cancellation;
use purr_kit::inference::{
    Decider, DecisionRequest, DecisionResponse, EmbedRequest, EmbedResponse, Embedder,
    GenerateResponse, Generator, ModelRef, ModelRequest, Operation, Provider, Stream, StreamEvent,
};
use purr_kit::{Error, ErrorKind, Result};

use super::control::ProviderTimer;

const GENERATION_OPERATIONS: [Operation; 5] = [
    Operation::Chat,
    Operation::Transcribe,
    Operation::Speech,
    Operation::Image,
    Operation::Video,
];

/// Wraps `inner` with the host call controls that are active.
///
/// No wrapper is added when neither cancellation nor a deadline timer is in
/// effect, so a provider without guards stays the exact adapter output. When
/// guards are active, each capability the inner provider advertises is
/// proxied; a provider that advertises no operation at all is refused rather
/// than used unguarded.
pub(crate) fn guard_provider(
    inner: Provider,
    request_timeout: Option<Duration>,
    stream_idle_timeout: Option<Duration>,
    timer: Option<Arc<dyn ProviderTimer>>,
    cancellation: Option<Cancellation>,
) -> Result<Provider> {
    if timer.is_none() && cancellation.is_none() {
        return Ok(inner);
    }

    let serves_generation = GENERATION_OPERATIONS
        .iter()
        .any(|operation| inner.accepted_options(*operation).is_some());
    let serves_embedding = inner.accepted_options(Operation::Embed).is_some();
    let serves_deciding = inner.accepted_options(Operation::Decide).is_some();

    let mut provider = None;
    if serves_generation {
        provider = Some(Provider::new(Arc::new(GuardedGenerator {
            inner: inner.clone(),
            request_timeout,
            stream_idle_timeout,
            timer: timer.clone(),
            cancellation: cancellation.clone(),
        })));
    }
    if serves_embedding {
        let embedder = Arc::new(GuardedEmbedder {
            inner: inner.clone(),
            request_timeout,
            timer: timer.clone(),
            cancellation: cancellation.clone(),
        });
        provider = Some(match provider {
            Some(provider) => provider.with_embedder(embedder),
            None => Provider::from_embedder(embedder),
        });
    }
    if serves_deciding {
        let decider = Arc::new(GuardedDecider {
            inner,
            request_timeout,
            timer,
            cancellation,
        });
        provider = Some(match provider {
            Some(provider) => provider.with_decider(decider),
            None => Provider::from_decider(decider),
        });
    }

    provider.ok_or_else(|| {
        Error::new(
            ErrorKind::Unsupported,
            "the provider adapter returned a provider with no served operations",
        )
        .at("operation")
    })
}

struct GuardedGenerator {
    inner: Provider,
    request_timeout: Option<Duration>,
    stream_idle_timeout: Option<Duration>,
    timer: Option<Arc<dyn ProviderTimer>>,
    cancellation: Option<Cancellation>,
}

#[async_trait]
impl Generator for GuardedGenerator {
    fn accepts(&self) -> &'static [&'static str] {
        self.inner.accepted_options(Operation::Chat).unwrap_or(&[])
    }

    fn accepts_for(&self, operation: Operation) -> Option<&'static [&'static str]> {
        self.inner.accepted_options(operation)
    }

    async fn generate(&self, model: &ModelRef, request: ModelRequest) -> Result<GenerateResponse> {
        guard_future(
            self.inner.generate(model, request),
            self.request_timeout,
            self.timer.as_ref(),
            self.cancellation.as_ref(),
            DeadlineKind::Request,
        )
        .await?
    }

    async fn generate_for(
        &self,
        operation: Operation,
        model: &ModelRef,
        request: ModelRequest,
    ) -> Result<GenerateResponse> {
        guard_future(
            self.inner.generate_for(operation, model, request),
            self.request_timeout,
            self.timer.as_ref(),
            self.cancellation.as_ref(),
            DeadlineKind::Request,
        )
        .await?
    }

    async fn generate_stream(
        &self,
        model: &ModelRef,
        request: ModelRequest,
    ) -> Result<Box<dyn Stream>> {
        let stream = guard_future(
            self.inner.generate_stream(model, request),
            self.request_timeout,
            self.timer.as_ref(),
            self.cancellation.as_ref(),
            DeadlineKind::Request,
        )
        .await??;
        Ok(Box::new(GuardedStream {
            inner: stream,
            idle_timeout: self.stream_idle_timeout,
            timer: self.timer.clone(),
            cancellation: self.cancellation.clone(),
            failure: None,
        }))
    }

    async fn generate_stream_for(
        &self,
        operation: Operation,
        model: &ModelRef,
        request: ModelRequest,
    ) -> Result<Box<dyn Stream>> {
        let stream = guard_future(
            self.inner.generate_stream_for(operation, model, request),
            self.request_timeout,
            self.timer.as_ref(),
            self.cancellation.as_ref(),
            DeadlineKind::Request,
        )
        .await??;
        Ok(Box::new(GuardedStream {
            inner: stream,
            idle_timeout: self.stream_idle_timeout,
            timer: self.timer.clone(),
            cancellation: self.cancellation.clone(),
            failure: None,
        }))
    }
}

struct GuardedEmbedder {
    inner: Provider,
    request_timeout: Option<Duration>,
    timer: Option<Arc<dyn ProviderTimer>>,
    cancellation: Option<Cancellation>,
}

#[async_trait]
impl Embedder for GuardedEmbedder {
    fn accepts(&self) -> &'static [&'static str] {
        self.inner.accepted_options(Operation::Embed).unwrap_or(&[])
    }

    async fn embed(&self, model: &ModelRef, request: EmbedRequest) -> Result<EmbedResponse> {
        guard_future(
            self.inner.embed(model, request),
            self.request_timeout,
            self.timer.as_ref(),
            self.cancellation.as_ref(),
            DeadlineKind::Request,
        )
        .await?
    }
}

struct GuardedDecider {
    inner: Provider,
    request_timeout: Option<Duration>,
    timer: Option<Arc<dyn ProviderTimer>>,
    cancellation: Option<Cancellation>,
}

#[async_trait]
impl Decider for GuardedDecider {
    fn accepts(&self) -> &'static [&'static str] {
        self.inner
            .accepted_options(Operation::Decide)
            .unwrap_or(&[])
    }

    async fn decide(&self, model: &ModelRef, request: DecisionRequest) -> Result<DecisionResponse> {
        guard_future(
            self.inner.decide(model, request),
            self.request_timeout,
            self.timer.as_ref(),
            self.cancellation.as_ref(),
            DeadlineKind::Request,
        )
        .await?
    }
}

struct GuardedStream {
    inner: Box<dyn Stream>,
    idle_timeout: Option<Duration>,
    timer: Option<Arc<dyn ProviderTimer>>,
    cancellation: Option<Cancellation>,
    failure: Option<Error>,
}

#[async_trait]
impl Stream for GuardedStream {
    async fn next(&mut self) -> Option<Result<StreamEvent>> {
        if self.failure.is_some() {
            return None;
        }
        match guard_future(
            self.inner.next(),
            self.idle_timeout,
            self.timer.as_ref(),
            self.cancellation.as_ref(),
            DeadlineKind::StreamIdle,
        )
        .await
        {
            Ok(Some(Ok(event))) => Some(Ok(event)),
            Ok(Some(Err(error))) => {
                self.failure = Some(error.clone());
                Some(Err(error))
            }
            Ok(None) => None,
            Err(error) => {
                self.failure = Some(error.clone());
                Some(Err(error))
            }
        }
    }

    fn result(self: Box<Self>) -> Result<GenerateResponse> {
        let GuardedStream { inner, failure, .. } = *self;
        if let Some(error) = failure {
            return Err(error);
        }
        inner.result()
    }

    async fn close(self: Box<Self>) {
        let GuardedStream { inner, .. } = *self;
        inner.close().await;
    }
}

#[derive(Clone, Copy)]
enum DeadlineKind {
    Request,
    StreamIdle,
}

async fn guard_future<F, T>(
    future: F,
    timeout: Option<Duration>,
    timer: Option<&Arc<dyn ProviderTimer>>,
    cancellation: Option<&Cancellation>,
    deadline_kind: DeadlineKind,
) -> Result<T>
where
    F: Future<Output = T> + Send,
{
    if let Some(cancellation) = cancellation {
        if cancellation.is_cancelled() {
            return Err(cancelled_error());
        }
    }
    if timeout.is_some() && timer.is_none() {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "a provider deadline cannot be enforced without a provider timer",
        )
        .at(deadline_field(deadline_kind)));
    }
    if timeout.is_none() && cancellation.is_none() {
        return Ok(future.await);
    }

    let mut future = Box::pin(future);
    let mut cancellation_wait = cancellation.map(|token| Box::pin(token.cancelled()));
    let mut timer_wait = match (timeout, timer) {
        (Some(duration), Some(timer)) => Some(timer.sleep(duration)),
        _ => None,
    };

    std::future::poll_fn(|context| {
        if let Poll::Ready(output) = future.as_mut().poll(context) {
            return Poll::Ready(Ok(output));
        }
        if let Some(wait) = cancellation_wait.as_mut() {
            if wait.as_mut().poll(context).is_ready() {
                return Poll::Ready(Err(cancelled_error()));
            }
        }
        if let Some(wait) = timer_wait.as_mut() {
            if wait.as_mut().poll(context).is_ready() {
                return Poll::Ready(Err(timeout_error(deadline_kind, timeout)));
            }
        }
        Poll::Pending
    })
    .await
}

fn cancelled_error() -> Error {
    Error::new(
        ErrorKind::Cancelled,
        "the model provider call was cancelled",
    )
}

fn timeout_error(deadline_kind: DeadlineKind, timeout: Option<Duration>) -> Error {
    let bound = match timeout {
        Some(duration) => format!(" after {duration:?}"),
        None => String::new(),
    };
    let message = match deadline_kind {
        DeadlineKind::Request => {
            format!("the model provider call exceeded its request deadline{bound}")
        }
        DeadlineKind::StreamIdle => {
            format!("the model provider stream was idle past its idle deadline{bound}")
        }
    };
    Error::new(ErrorKind::Timeout, message).at(deadline_field(deadline_kind))
}

fn deadline_field(deadline_kind: DeadlineKind) -> &'static str {
    match deadline_kind {
        DeadlineKind::Request => "timeout",
        DeadlineKind::StreamIdle => "stream_idle_timeout",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::Arc;

    use async_trait::async_trait;
    use purr_kit::inference::Stream;
    use purr_kit::{Error, ErrorKind, Result};

    use super::*;
    use crate::test_support::{block_on, ManualTimer};
    use crate::{
        BuiltProvider, ConfiguredProvider, ProviderAdapter, ProviderCallControl, ProviderCatalog,
        ProviderConfig, ProviderSelection, ProviderTimer, ScriptedGate, ScriptedGenerator,
        ScriptedProviderAdapter,
    };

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

    fn expect_signal(result: std::result::Result<(), mpsc::RecvError>, context: &str) {
        if result.is_err() {
            panic!("{context}: the signal sender dropped");
        }
    }

    fn model_ref(value: &str) -> ModelRef {
        expect_ok(ModelRef::new(value), "valid model reference")
    }

    fn scripted_config() -> ProviderConfig {
        ProviderConfig::new(expect_ok(
            ProviderSelection::new("local", "model"),
            "valid selection",
        ))
    }

    fn catalog_with_scripted(
        control: ProviderCallControl,
        generator: Arc<ScriptedGenerator>,
        config: &ProviderConfig,
    ) -> ConfiguredProvider {
        let adapter = expect_ok(
            ScriptedProviderAdapter::new("local", generator as Arc<dyn Generator>),
            "scripted adapter",
        );
        let mut catalog = ProviderCatalog::new().with_call_control(control);
        expect_ok(
            catalog.register("local", Arc::new(adapter)),
            "register local",
        );
        expect_ok(catalog.resolve(config), "resolve configured provider")
    }

    fn join_result(
        handle: std::thread::JoinHandle<Result<GenerateResponse>>,
    ) -> Result<GenerateResponse> {
        match handle.join() {
            Ok(result) => result,
            Err(_) => panic!("the provider call thread panicked"),
        }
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

    #[test]
    fn a_configured_request_deadline_times_out_with_the_timeout_kind_and_field() {
        let gate = ScriptedGate::new();
        let (entered_tx, entered_rx): (Sender<()>, Receiver<()>) = mpsc::channel();
        let generator = Arc::new(
            expect_ok(
                ScriptedGenerator::with_text("local/model", "late"),
                "scripted generator",
            )
            .with_gate(gate)
            .with_entry_signal(entered_tx),
        );
        let timer = Arc::new(ManualTimer::new());
        let config = expect_ok(
            scripted_config().with_request_timeout(Duration::from_millis(250)),
            "request timeout",
        );
        let configured = catalog_with_scripted(
            ProviderCallControl::new().with_timer(Arc::clone(&timer) as Arc<dyn ProviderTimer>),
            Arc::clone(&generator),
            &config,
        );
        let provider = configured.into_provider();
        let model = model_ref("local/model");
        let handle = std::thread::spawn(move || {
            block_on(provider.generate(&model, ModelRequest::default()))
        });
        expect_signal(entered_rx.recv(), "provider entry");
        assert_eq!(timer.durations(), vec![Duration::from_millis(250)]);
        timer.fire_all();
        let error = expect_err(join_result(handle), "timed out provider call");
        assert_eq!(error.kind, ErrorKind::Timeout);
        assert_eq!(error.field.as_deref(), Some("timeout"));
        assert!(error.message.contains("250ms"), "{error:?}");
        assert_eq!(generator.request_count(), 1);
    }

    #[test]
    fn a_pre_cancelled_token_refuses_the_call_before_the_generator_runs() {
        let generator = Arc::new(expect_ok(
            ScriptedGenerator::with_text("local/model", "unused"),
            "scripted generator",
        ));
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let configured = catalog_with_scripted(
            ProviderCallControl::new().with_cancellation(cancellation),
            Arc::clone(&generator),
            &scripted_config(),
        );
        let model = model_ref("local/model");
        let error = expect_err(
            block_on(
                configured
                    .provider()
                    .generate(&model, ModelRequest::default()),
            ),
            "pre-cancelled call",
        );
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert_eq!(generator.request_count(), 0);
    }

    #[test]
    fn cancelling_an_in_flight_call_wakes_the_wait_and_keeps_the_cancelled_kind() {
        let gate = ScriptedGate::new();
        let (entered_tx, entered_rx): (Sender<()>, Receiver<()>) = mpsc::channel();
        let generator = Arc::new(
            expect_ok(
                ScriptedGenerator::with_text("local/model", "late"),
                "scripted generator",
            )
            .with_gate(gate)
            .with_entry_signal(entered_tx),
        );
        let cancellation = Cancellation::new();
        let configured = catalog_with_scripted(
            ProviderCallControl::new().with_cancellation(cancellation.clone()),
            Arc::clone(&generator),
            &scripted_config(),
        );
        let provider = configured.into_provider();
        let model = model_ref("local/model");
        let handle = std::thread::spawn(move || {
            block_on(provider.generate(&model, ModelRequest::default()))
        });
        expect_signal(entered_rx.recv(), "provider entry");
        cancellation.cancel();
        let error = expect_err(join_result(handle), "cancelled provider call");
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert_eq!(error.field, None);
        assert_eq!(generator.request_count(), 1);
    }

    #[test]
    fn an_inner_provider_error_kind_survives_active_call_guards() {
        let error = Error::new(ErrorKind::Unavailable, "upstream is down")
            .at("upstream")
            .retry_after(1_500);
        let built = BuiltProvider::new(
            Provider::new(Arc::new(FailingGenerator {
                error: error.clone(),
            })),
            model_ref("local/model"),
        );
        let mut catalog = ProviderCatalog::new()
            .with_call_control(ProviderCallControl::new().with_cancellation(Cancellation::new()));
        expect_ok(
            catalog.register(
                "local",
                Arc::new(PrebuiltAdapter {
                    built,
                    enforces_timeouts: false,
                }),
            ),
            "register failing adapter",
        );
        let configured = expect_ok(
            catalog.resolve(&scripted_config()),
            "resolve failing adapter",
        );
        let model = model_ref("local/model");
        let returned = expect_err(
            block_on(
                configured
                    .provider()
                    .generate(&model, ModelRequest::default()),
            ),
            "failing provider call",
        );
        assert_eq!(returned, error);
        assert_eq!(returned.kind, ErrorKind::Unavailable);
        assert_eq!(returned.field.as_deref(), Some("upstream"));
        assert_eq!(returned.retry_after_millis, Some(1_500));
    }

    #[test]
    fn a_stream_idle_deadline_times_out_and_latches_the_stream_failure() {
        let (started_tx, started_rx): (Sender<()>, Receiver<()>) = mpsc::channel();
        let built = BuiltProvider::new(
            Provider::new(Arc::new(PendingStreamGenerator {
                started: Some(started_tx),
            })),
            model_ref("local/model"),
        );
        let mut catalog = ProviderCatalog::new();
        let timer = Arc::new(ManualTimer::new());
        catalog = catalog.with_call_control(
            ProviderCallControl::new().with_timer(Arc::clone(&timer) as Arc<dyn ProviderTimer>),
        );
        expect_ok(
            catalog.register(
                "local",
                Arc::new(PrebuiltAdapter {
                    built,
                    enforces_timeouts: false,
                }),
            ),
            "register pending stream adapter",
        );
        let config = expect_ok(
            scripted_config().with_stream_idle_timeout(Duration::from_millis(75)),
            "stream idle timeout",
        );
        let configured = expect_ok(catalog.resolve(&config), "resolve pending stream");
        let provider = configured.into_provider();
        let model = model_ref("local/model");
        let handle = std::thread::spawn(move || {
            let mut stream = block_on(provider.generate_stream(&model, ModelRequest::default()))?;
            let event = block_on(stream.next());
            let result = stream.result();
            Ok::<_, Error>((event, result))
        });
        expect_signal(started_rx.recv(), "stream next started");
        assert_eq!(timer.durations(), vec![Duration::from_millis(75)]);
        timer.fire_all();
        let (event, result) = match handle.join() {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => panic!("the stream setup failed: {error}"),
            Err(_) => panic!("the stream thread panicked"),
        };
        let event_error = match event {
            Some(Err(error)) => error,
            Some(Ok(other)) => panic!("expected a stream timeout, got {other:?}"),
            None => panic!("the stream ended without reporting the timeout"),
        };
        assert_eq!(event_error.kind, ErrorKind::Timeout);
        assert_eq!(event_error.field.as_deref(), Some("stream_idle_timeout"));
        assert!(event_error.message.contains("75ms"), "{event_error:?}");
        let result_error = match result {
            Ok(_) => panic!("a timed out stream must not produce an answer"),
            Err(error) => error,
        };
        assert_eq!(result_error.kind, ErrorKind::Timeout);
        assert_eq!(result_error.field.as_deref(), Some("stream_idle_timeout"));
    }

    struct FailingGenerator {
        error: Error,
    }

    #[async_trait]
    impl Generator for FailingGenerator {
        async fn generate(
            &self,
            _model: &ModelRef,
            _request: ModelRequest,
        ) -> Result<GenerateResponse> {
            Err(self.error.clone())
        }

        async fn generate_stream(
            &self,
            _model: &ModelRef,
            _request: ModelRequest,
        ) -> Result<Box<dyn Stream>> {
            Err(self.error.clone())
        }
    }

    struct PendingStreamGenerator {
        started: Option<Sender<()>>,
    }

    #[async_trait]
    impl Generator for PendingStreamGenerator {
        async fn generate(
            &self,
            _model: &ModelRef,
            _request: ModelRequest,
        ) -> Result<GenerateResponse> {
            Err(Error::unsupported("this test provider only streams"))
        }

        async fn generate_stream(
            &self,
            _model: &ModelRef,
            _request: ModelRequest,
        ) -> Result<Box<dyn Stream>> {
            Ok(Box::new(PendingStream {
                started: self.started.clone(),
            }))
        }
    }

    struct PendingStream {
        started: Option<Sender<()>>,
    }

    #[async_trait]
    impl Stream for PendingStream {
        async fn next(&mut self) -> Option<Result<StreamEvent>> {
            if let Some(started) = self.started.take() {
                let _sent = started.send(());
            }
            std::future::pending::<()>().await;
            None
        }

        fn result(self: Box<Self>) -> Result<GenerateResponse> {
            Err(Error::internal("no answer was produced"))
        }

        async fn close(self: Box<Self>) {}
    }
}
