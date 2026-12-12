//! The Rust capability seam a Lua realm calls through.
//!
//! The dispatcher is injected by the runtime that owns the realm. A Lua
//! package can call `freya.llm.generate` or `freya.tools.invoke`, but it never
//! supplies the caller identity: the realm attaches the [`CallContext`] that
//! the Rust caller created for the invocation.

use freya_kernel::{Cancellation, KernelName, PluginId};

use crate::error::LuaHostError;
use crate::value::HostValue;

/// The Rust-owned identity attached to one Lua invocation.
///
/// Lua cannot construct or modify this value. It is formed by the host before
/// a callback runs and is used for every host request made by that callback.
#[derive(Clone, Debug, Default)]
pub struct CallContext {
    app: Option<KernelName>,
    instance: Option<KernelName>,
    run: Option<KernelName>,
    plugin: Option<PluginId>,
    cancellation: Cancellation,
}

impl CallContext {
    /// Creates a context with no identity and a fresh cancellation token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the application identity, when the call belongs to one.
    pub fn app_id(&self) -> Option<&KernelName> {
        self.app.as_ref()
    }

    /// Returns the app-instance identity, when the call belongs to one.
    pub fn instance_id(&self) -> Option<&KernelName> {
        self.instance.as_ref()
    }

    /// Returns the run identity, when the call belongs to one.
    pub fn run_id(&self) -> Option<&KernelName> {
        self.run.as_ref()
    }

    /// Returns the plugin identity that owns the Lua callback.
    pub fn plugin_id(&self) -> Option<&PluginId> {
        self.plugin.as_ref()
    }

    /// Returns the cancellation token shared with the Rust caller.
    pub const fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }

    /// Returns whether the Rust caller has cancelled the invocation.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Sets the application identity.
    pub fn with_app(mut self, app: impl Into<KernelName>) -> Self {
        self.app = Some(app.into());
        self
    }

    /// Sets the app-instance identity.
    pub fn with_instance(mut self, instance: impl Into<KernelName>) -> Self {
        self.instance = Some(instance.into());
        self
    }

    /// Sets the run identity.
    pub fn with_run(mut self, run: impl Into<KernelName>) -> Self {
        self.run = Some(run.into());
        self
    }

    /// Sets the plugin identity that owns the callback.
    pub fn with_plugin(mut self, plugin: PluginId) -> Self {
        self.plugin = Some(plugin);
        self
    }

    /// Replaces the cancellation token.
    pub fn with_cancellation(mut self, cancellation: Cancellation) -> Self {
        self.cancellation = cancellation;
        self
    }
}

/// One model call requested by a Lua package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostLlmRequest {
    /// The user prompt.
    pub prompt: String,
    /// Optional system instruction.
    pub system: Option<String>,
    /// Optional `vendor/name` model reference.
    pub model: Option<String>,
    /// Optional generated-token ceiling.
    pub max_output_tokens: Option<u32>,
}

impl HostLlmRequest {
    /// Creates a request for one prompt.
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            system: None,
            model: None,
            max_output_tokens: None,
        }
    }
}

/// One tool call the model requested.
#[derive(Clone, Debug, PartialEq)]
pub struct HostToolCall {
    /// The provider-assigned call identity.
    pub id: String,
    /// The tool name.
    pub name: String,
    /// The decoded argument object.
    pub arguments: HostValue,
}

/// The model answer returned to Lua.
#[derive(Clone, Debug, PartialEq)]
pub struct HostLlmResponse {
    /// The visible assistant text.
    pub text: String,
    /// The model that answered, as `vendor/name`.
    pub model: String,
    /// The provider stop reason, in lower-case form.
    pub finish: String,
    /// Tool calls the model requested.
    pub tool_calls: Vec<HostToolCall>,
}

/// The operations a runtime provides to Lua packages.
pub trait HostDispatcher: Send + Sync {
    /// Runs one model call.
    ///
    /// # Errors
    ///
    /// The provider failed, the request is invalid or the caller cancelled.
    fn generate(
        &self,
        request: HostLlmRequest,
        context: &CallContext,
    ) -> Result<HostLlmResponse, LuaHostError>;

    /// Runs one tool through the runtime's purr-kit registry.
    ///
    /// # Errors
    ///
    /// The tool is unknown, its execution failed or the caller cancelled.
    fn invoke_tool(
        &self,
        name: &str,
        arguments: &HostValue,
        context: &CallContext,
    ) -> Result<HostValue, LuaHostError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_context_carries_caller_identity_and_cancellation() {
        let cancellation = Cancellation::new();
        let context = CallContext::new()
            .with_app("app")
            .with_instance("instance")
            .with_run("run")
            .with_plugin(PluginId::new("plugin"))
            .with_cancellation(cancellation.clone());
        assert_eq!(context.app_id().map(KernelName::as_str), Some("app"));
        assert_eq!(
            context.instance_id().map(KernelName::as_str),
            Some("instance")
        );
        assert_eq!(context.run_id().map(KernelName::as_str), Some("run"));
        assert!(!context.is_cancelled());
        cancellation.cancel();
        assert!(context.is_cancelled());
    }
}
