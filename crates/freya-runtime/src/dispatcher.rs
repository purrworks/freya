//! The runtime implementation of the Lua host capability seam.
//!
//! `generate` hands the provider future to the runtime's Tokio host executor
//! and waits on a oneshot result on the calling realm thread. The realm thread
//! parks until either the host result arrives or the caller cancels; it never
//! polls the provider future itself, so a `reqwest`/`hyper` future always runs
//! with an ambient Tokio reactor.
//!
//! `invoke_tool` runs its purr-kit future on the calling realm thread. That is
//! deliberate: Lua tools call back into their own realm, and a realm command
//! enqueued from another executor worker would wait behind the owner thread
//! that is already waiting for the tool. The tool future therefore blocks only
//! the realm that dispatched it, never a host executor worker. Callers outside
//! a realm use the genuinely asynchronous [`RuntimeHandle::invoke_tool`].
//!
//! [`RuntimeHandle::invoke_tool`]: crate::RuntimeHandle::invoke_tool

use std::future::Future;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Wake, Waker};

use freya_kernel::Cancellation;
use freya_lua_host::{
    CallContext, HostDispatcher, HostLlmRequest, HostLlmResponse, HostToolCall, HostValue,
    LuaHostError, LuaHostErrorCode,
};
use purr_kit::inference::{FinishReason, ModelRef, ModelRequest};
use purr_kit::message::{Content, Message, Part, ToolArguments, ToolName};
use purr_kit::tool::CapSet;
use tokio::sync::oneshot;

use crate::runtime::{AppInstance, RuntimeState};

/// One runtime capability dispatcher shared by every Lua realm.
///
/// A realm thread outlives the `RuntimeHandle` that created it until its
/// owning realm is dropped, so it must not keep the runtime state alive. The
/// dispatcher holds a weak reference and upgrades it per call: a call that
/// arrives after the runtime dropped reports `HOST_UNAVAILABLE` instead of
/// resurrecting the runtime or leaking its executor and realm threads.
pub(crate) struct RuntimeDispatcher {
    pub(crate) state: Weak<RuntimeState>,
}

impl RuntimeDispatcher {
    fn state(&self) -> Result<Arc<RuntimeState>, LuaHostError> {
        self.state.upgrade().ok_or_else(|| {
            LuaHostError::new(
                LuaHostErrorCode::HostUnavailable,
                "the runtime that owns this Lua realm has been dropped",
            )
        })
    }
}

impl HostDispatcher for RuntimeDispatcher {
    fn generate(
        &self,
        request: HostLlmRequest,
        context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError> {
        let state = self.state()?;
        let instance: Arc<AppInstance> = state.running_instance(context)?;
        if context.is_cancelled() {
            return Err(cancelled("the model call was cancelled before dispatch"));
        }

        let model = match request.model {
            Some(model) => Some(ModelRef::new(model).map_err(|error| {
                LuaHostError::new(
                    LuaHostErrorCode::ValueInvalid,
                    format!("the requested model reference is invalid: {error}"),
                )
            })?),
            None => None,
        };
        let mut messages = Vec::new();
        if let Some(system) = request.system {
            messages.push(Message::system(system));
        }
        messages.push(Message::user(request.prompt));
        let model_request = ModelRequest {
            model,
            messages: messages.into(),
            max_output_tokens: request.max_output_tokens,
            ..ModelRequest::default()
        };

        let provider = state.provider.clone();
        let receiver = state
            .host
            .spawn(async move { provider.generate(model_request).await })?;
        let generated = block_on_cancellable(host_result(receiver), context.cancellation())?;
        let response = generated?.map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::HostFailed,
                format!("the model provider failed: {error}"),
            )
        })?;
        if context.is_cancelled() {
            return Err(cancelled("the model result arrived after cancellation"));
        }
        if instance.is_stopped() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the app instance stopped while the model call was running",
            ));
        }

        let mut tool_calls = Vec::new();
        for part in &response.message.content.0 {
            if let Part::ToolCall { call } = part {
                let arguments =
                    HostValue::from_json_str(call.arguments.raw(), &state.value_limits)?;
                tool_calls.push(HostToolCall {
                    id: call.id.clone(),
                    name: call.name.as_str().to_owned(),
                    arguments,
                });
            }
        }

        Ok(HostLlmResponse {
            text: response.message.content.as_text(),
            model: response.model.as_str().to_owned(),
            finish: finish_name(response.finish).to_owned(),
            tool_calls,
        })
    }

    fn invoke_tool(
        &self,
        name: &str,
        arguments: &HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError> {
        let state = self.state()?;
        let instance: Arc<AppInstance> = state.running_instance(context)?;
        if context.is_cancelled() {
            return Err(cancelled("the tool call was cancelled before dispatch"));
        }
        let name = ToolName::new(name).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!("the tool name is invalid: {error}"),
            )
        })?;
        let json = arguments.to_json();
        if !json.is_object() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                "tool arguments must be an object",
            ));
        }
        let text = serde_json::to_string(&json).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!("tool arguments are not valid JSON: {error}"),
            )
        })?;
        let arguments = ToolArguments::new(&text).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::ValueInvalid,
                format!("tool arguments are invalid: {error}"),
            )
        })?;
        let capabilities = CapSet::new();
        let content = block_on_cancellable(
            instance
                .registry()
                .call(&name, &capabilities.view(), &arguments),
            context.cancellation(),
        )?;
        let content = content.map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::HostFailed,
                format!("the tool call failed: {error}"),
            )
        })?;
        if context.is_cancelled() {
            return Err(cancelled("the tool result arrived after cancellation"));
        }
        if instance.is_stopped() {
            return Err(LuaHostError::new(
                LuaHostErrorCode::RealmClosed,
                "the app instance stopped while the tool call was running",
            ));
        }
        Ok(content_to_value(&content, &state.value_limits))
    }
}

fn content_to_value(content: &Content, limits: &freya_lua_host::ValueLimits) -> HostValue {
    let text = content.as_text();
    match HostValue::from_json_str(&text, limits) {
        Ok(value) => value,
        Err(_) => HostValue::String(text),
    }
}

fn finish_name(finish: FinishReason) -> &'static str {
    match finish {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::ContentFilter => "content_filter",
        FinishReason::Error => "error",
    }
}

fn cancelled(message: &'static str) -> LuaHostError {
    LuaHostError::new(LuaHostErrorCode::Cancelled, message)
}

/// Drives one host result while observing the caller's cancellation token.
///
/// The receiver is a oneshot completed by a worker of the Tokio host executor,
/// so the future never owns provider work. A sender that disappears means the
/// host task panicked or the executor shut down; both are reported as a host
/// failure rather than as cancellation.
async fn host_result<T>(receiver: oneshot::Receiver<T>) -> Result<T, LuaHostError> {
    receiver.await.map_err(|_| {
        LuaHostError::new(
            LuaHostErrorCode::HostFailed,
            "the host executor dropped the model result",
        )
    })
}

/// Drives one host future while observing the caller's cancellation token.
///
/// The thread parks until a waker fires; it never polls in a loop. A future
/// that cannot be cancelled blocks this one calling realm thread only, not the
/// host executor or another realm. Callers outside a realm await the async API
/// instead of calling this function.
pub(crate) fn block_on_cancellable<F>(
    future: F,
    cancellation: &Cancellation,
) -> Result<F::Output, LuaHostError>
where
    F: Future,
{
    let mut future = Box::pin(future);
    let mut wait = Box::pin(cancellation.cancelled());
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(()) = wait.as_mut().poll(&mut context) {
            return Err(cancelled("the host operation was cancelled"));
        }
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Ok(output);
        }
        std::thread::park();
    }
}

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dispatcher_whose_runtime_dropped_reports_host_unavailable() {
        let dispatcher = RuntimeDispatcher { state: Weak::new() };
        let context = CallContext::new();

        let generated = match dispatcher.generate(HostLlmRequest::new("hello"), &context) {
            Ok(_) => panic!("a dispatcher without a runtime must not generate"),
            Err(error) => error,
        };
        assert_eq!(generated.code(), LuaHostErrorCode::HostUnavailable);

        let invoked = match dispatcher.invoke_tool("search", &HostValue::Null, &context) {
            Ok(_) => panic!("a dispatcher without a runtime must not invoke a tool"),
            Err(error) => error,
        };
        assert_eq!(invoked.code(), LuaHostErrorCode::HostUnavailable);
    }
}
