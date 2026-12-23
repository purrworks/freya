//! A deterministic purr-kit generator for composition and end-to-end tests.
//!
//! The generator returns a real [`purr_kit::inference::GenerateResponse`] through
//! the real [`Generator`] trait, so a caller still passes purr-kit's request,
//! option and accounting checks. It records each [`ModelRequest`] and the
//! [`ModelRef`] it was called with, and can wait on a [`ScriptedGate`] to make
//! cancellation and late-result tests deterministic.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use purr_kit::inference::{
    FinishReason, GenerateResponse, Generator, ModelRef, ModelRequest, Outcome, Stream, StreamEvent,
};
use purr_kit::message::{Content, Message, Part};
use purr_kit::{Error, ErrorKind, Result};

/// A one-shot gate an async test can open from another thread.
#[derive(Clone, Default)]
pub struct ScriptedGate {
    inner: Arc<GateInner>,
}

#[derive(Default)]
struct GateInner {
    open: Mutex<bool>,
    waiters: Mutex<Vec<Waker>>,
}

impl ScriptedGate {
    /// Creates a closed gate.
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the gate and wakes every waiter.
    pub fn open(&self) {
        *lock(&self.inner.open) = true;
        let waiters = std::mem::take(&mut *lock(&self.inner.waiters));
        for waker in waiters {
            waker.wake();
        }
    }

    /// Returns whether the gate is open.
    pub fn is_open(&self) -> bool {
        *lock(&self.inner.open)
    }

    /// Waits until the gate opens.
    pub async fn wait(&self) {
        std::future::poll_fn(|context| self.poll(context)).await;
    }

    fn poll(&self, context: &Context<'_>) -> Poll<()> {
        if *lock(&self.inner.open) {
            return Poll::Ready(());
        }
        lock(&self.inner.waiters).push(context.waker().clone());
        if *lock(&self.inner.open) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl std::fmt::Debug for ScriptedGate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScriptedGate")
            .field("open", &self.is_open())
            .finish()
    }
}

/// A generator that answers with one scripted response.
pub struct ScriptedGenerator {
    response: GenerateResponse,
    requests: Mutex<Vec<ModelRequest>>,
    models: Mutex<Vec<ModelRef>>,
    gate: Option<ScriptedGate>,
    entered: Mutex<Option<Sender<()>>>,
}

impl ScriptedGenerator {
    /// Creates a generator from a complete response.
    pub fn new(response: GenerateResponse) -> Self {
        Self {
            response,
            requests: Mutex::new(Vec::new()),
            models: Mutex::new(Vec::new()),
            gate: None,
            entered: Mutex::new(None),
        }
    }

    /// Creates a text response for `model`.
    ///
    /// # Errors
    ///
    /// The model reference is not `vendor/name`.
    pub fn with_text(model: &str, text: impl Into<String>) -> Result<Self> {
        let model = ModelRef::new(model)?;
        Ok(Self::new(GenerateResponse {
            model,
            message: Message::assistant(text),
            finish: FinishReason::Stop,
            outcome: Outcome::default(),
            warnings: Vec::new(),
        }))
    }

    /// Creates a response that contains text and one tool call.
    ///
    /// # Errors
    ///
    /// The model reference is not `vendor/name`.
    pub fn with_tool_call(
        model: &str,
        text: impl Into<String>,
        call: purr_kit::message::ToolCall,
    ) -> Result<Self> {
        let model = ModelRef::new(model)?;
        let mut parts = Vec::new();
        let text = text.into();
        if !text.is_empty() {
            parts.push(Part::Text { text });
        }
        parts.push(Part::ToolCall { call });
        Ok(Self::new(GenerateResponse {
            model,
            message: Message {
                role: purr_kit::message::Role::Assistant,
                content: Content::new(parts),
                metadata: None,
            },
            finish: FinishReason::ToolCalls,
            outcome: Outcome::default(),
            warnings: Vec::new(),
        }))
    }

    /// Makes every call wait until `gate` opens.
    pub fn with_gate(mut self, gate: ScriptedGate) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Sends one unit on `entered` when a call starts.
    pub fn with_entry_signal(mut self, entered: Sender<()>) -> Self {
        self.entered = Mutex::new(Some(entered));
        self
    }

    /// Returns every request observed so far.
    pub fn requests(&self) -> Vec<ModelRequest> {
        lock(&self.requests).clone()
    }

    /// Returns the model reference of every call observed so far.
    pub fn models(&self) -> Vec<ModelRef> {
        lock(&self.models).clone()
    }

    /// Returns how many calls this generator answered.
    pub fn request_count(&self) -> usize {
        lock(&self.requests).len()
    }

    async fn begin(&self, model: &ModelRef, request: ModelRequest) -> Result<()> {
        lock(&self.requests).push(request);
        lock(&self.models).push(model.clone());
        if let Some(entered) = lock(&self.entered).take() {
            let _sent = entered.send(());
        }
        if let Some(gate) = &self.gate {
            gate.wait().await;
        }
        Ok(())
    }
}

#[async_trait]
impl Generator for ScriptedGenerator {
    async fn generate(&self, model: &ModelRef, request: ModelRequest) -> Result<GenerateResponse> {
        self.begin(model, request).await?;
        Ok(self.response.clone())
    }

    async fn generate_stream(
        &self,
        model: &ModelRef,
        request: ModelRequest,
    ) -> Result<Box<dyn Stream>> {
        self.begin(model, request).await?;
        let mut events = VecDeque::new();
        events.push_back(StreamEvent::Start {
            request_id: None,
            response_id: None,
        });
        let text = self.response.message.content.as_text();
        if !text.is_empty() {
            events.push_back(StreamEvent::Text { index: 0, text });
        }
        events.push_back(StreamEvent::End {
            finish: self.response.finish,
        });
        Ok(Box::new(ScriptedStream {
            response: self.response.clone(),
            events,
            finished: false,
        }))
    }
}

/// The stream returned by [`ScriptedGenerator::generate_stream`].
struct ScriptedStream {
    response: GenerateResponse,
    events: VecDeque<StreamEvent>,
    finished: bool,
}

#[async_trait]
impl Stream for ScriptedStream {
    async fn next(&mut self) -> Option<Result<StreamEvent>> {
        let event = self.events.pop_front();
        if event.is_none() {
            self.finished = true;
        }
        event.map(Ok)
    }

    fn result(self: Box<Self>) -> Result<GenerateResponse> {
        if self.finished {
            Ok(self.response)
        } else {
            Err(Error::new(
                ErrorKind::Internal,
                "a scripted stream was asked for its result before it ended",
            ))
        }
    }

    async fn close(self: Box<Self>) {}
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_kit::inference::{Provider, StreamEvent};
    use std::task::{Context, Poll, Waker};

    fn expect_ok<T>(result: Result<T>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("expected success, got {error}"),
        }
    }

    #[test]
    fn the_scripted_generator_answers_through_the_provider_door() {
        let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "hello"));
        let provider = Provider::new(Arc::new(generator));
        let model = expect_ok(ModelRef::new("scripted/model"));
        let request = ModelRequest::default();
        let response = expect_ok(crate::test_support::block_on(
            provider.generate(&model, request),
        ));
        assert_eq!(response.message.content.as_text(), "hello");
    }

    #[test]
    fn a_call_records_the_real_model_request() {
        let generator = Arc::new(expect_ok(ScriptedGenerator::with_text(
            "scripted/model",
            "hello",
        )));
        let model = expect_ok(ModelRef::new("scripted/model"));
        let request = ModelRequest {
            messages: vec![Message::user("question")].into(),
            ..ModelRequest::default()
        };
        let answer = expect_ok(crate::test_support::block_on(
            generator.generate(&model, request),
        ));
        assert_eq!(answer.message.content.as_text(), "hello");
        let requests = generator.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].messages.len(), 1);
    }

    #[test]
    fn the_scripted_stream_returns_real_stream_events_and_a_response() {
        let generator = Arc::new(expect_ok(ScriptedGenerator::with_text(
            "scripted/model",
            "streamed hello",
        )));
        let provider = Provider::new(generator as Arc<dyn Generator>);
        let model = expect_ok(ModelRef::new("scripted/model"));
        let request = ModelRequest {
            messages: vec![Message::user("question")].into(),
            ..ModelRequest::default()
        };
        let mut stream = expect_ok(crate::test_support::block_on(
            provider.generate_stream(&model, request),
        ));
        let mut text = String::new();
        loop {
            match crate::test_support::block_on(stream.next()) {
                Some(Ok(StreamEvent::Text { text: chunk, .. })) => text.push_str(&chunk),
                Some(Ok(_event)) => {}
                Some(Err(error)) => panic!("stream failed: {error}"),
                None => break,
            }
        }
        let response = expect_ok(stream.result());
        assert_eq!(text, "streamed hello");
        assert_eq!(response.message.content.as_text(), "streamed hello");
    }

    #[test]
    fn a_closed_gate_makes_the_call_pending() {
        let gate = ScriptedGate::new();
        let generator = expect_ok(ScriptedGenerator::with_text("scripted/model", "hello"))
            .with_gate(gate.clone());
        let model = expect_ok(ModelRef::new("scripted/model"));
        let mut future = generator.generate(&model, ModelRequest::default());
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        assert!(matches!(future.as_mut().poll(&mut context), Poll::Pending));
        gate.open();
        assert!(matches!(
            future.as_mut().poll(&mut context),
            Poll::Ready(Ok(_))
        ));
    }
}
