//! Host-facing extension primitives contributed by Lua package activations.
//!
//! Packages contribute three kinds of extension state, each staged while the
//! entry chunk loads and effect-bound to its activation generation:
//!
//! - prompt sections (`freya.prompt.register`), collected by the host in
//!   deterministic order as bounded text contributions;
//! - backend hooks (`freya.hooks.register`), invoked by the host in
//!   deterministic order with a closed `observe`/`transform`/`intercept` mode;
//! - scoped live event subscriptions and emissions (`freya.events`), dispatched
//!   through the kernel event registry.
//!
//! This module defines only the host/loop-facing contracts and the bounded
//! collection and invocation mechanics. It builds no agent loop, prompt
//! assembly policy, chat prompt or skill-specific behaviour; the Lua
//! `freya.prompt.collect` and `freya.hooks.invoke` SDK seams and the built-in
//! `bundles/default-loop` Lua plugin package decide when to collect sections
//! or invoke hooks.

use std::future::Future;
use std::task::Poll;

use freya_kernel::{Generation, PluginId};
use freya_lua_host::{
    CallContext, Cancellation, HostValue, LuaBackendHookMode, LuaHostError, LuaHostErrorCode,
    RealmFuture, ValueLimits,
};

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::lua::LuaPackageRuntime;
use crate::runtime::AppInstance;

/// The versioned contract spelling of host-collected prompt sections.
pub const PROMPT_SECTION_PROTOCOL_VERSION: &str = "prompt-section/v1";

/// The versioned contract spelling of host-invoked backend hooks.
pub const BACKEND_HOOK_PROTOCOL_VERSION: &str = "backend-hook/v1";

/// The versioned contract spelling of scoped Lua live events.
pub const SCOPED_EVENT_PROTOCOL_VERSION: &str = "scoped-event/v1";

/// Maximum number of prompt sections one collection may return.
pub const MAX_PROMPT_SECTIONS: usize = 64;

/// Maximum UTF-8 byte length of one prompt section callback's text.
pub const MAX_PROMPT_SECTION_BYTES: usize = 8 * 1024;

/// Maximum total UTF-8 byte length of all collected prompt sections.
pub const MAX_PROMPT_TOTAL_BYTES: usize = 64 * 1024;

/// Maximum bounded size of a prompt-section callback context value.
pub const MAX_PROMPT_CONTEXT_BYTES: usize = 64 * 1024;

/// Maximum number of backend-hook handlers one invocation may run.
pub const MAX_BACKEND_HOOK_HANDLERS: usize = 64;

/// Maximum bounded size of a backend-hook payload and replacement payload.
pub const MAX_BACKEND_HOOK_PAYLOAD_BYTES: usize = 64 * 1024;

/// The closed dispatch mode vocabulary of a backend hook.
///
/// The lowercase [`BackendHookMode::as_str`] spelling matches the Lua
/// `freya.hooks.register` `mode` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BackendHookMode {
    /// Observe the payload without replacing it.
    Observe,
    /// Return the replacement payload for later handlers.
    Transform,
    /// Return a decision with an optional replacement payload and stop flag.
    Intercept,
}

impl BackendHookMode {
    /// Returns the stable lowercase spelling of the mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Transform => "transform",
            Self::Intercept => "intercept",
        }
    }

    /// Parses the closed lowercase mode vocabulary.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "observe" => Some(Self::Observe),
            "transform" => Some(Self::Transform),
            "intercept" => Some(Self::Intercept),
            _ => None,
        }
    }
}

/// A request to collect the prompt sections of one live app instance.
///
/// The context value is passed unchanged to each active section callback; it
/// must satisfy the runtime value limits and [`MAX_PROMPT_CONTEXT_BYTES`].
/// Callbacks run on their owning realm owner threads, in deterministic order:
/// ascending priority, then ascending section id, then ascending plugin
/// identity.
#[derive(Clone, Debug)]
pub struct PromptSectionRequest {
    context: HostValue,
    cancellation: Option<Cancellation>,
}

impl PromptSectionRequest {
    /// Creates a request with an empty bounded context value.
    pub fn new(context: HostValue) -> Self {
        Self {
            context,
            cancellation: None,
        }
    }

    /// Attaches a cancellation token observed before and between section
    /// callbacks and propagated to the callbacks' Rust-owned call contexts.
    pub fn with_cancellation(mut self, cancellation: Cancellation) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Returns the bounded callback context.
    pub fn context(&self) -> &HostValue {
        &self.context
    }
}

/// One bounded prompt section contribution returned by collection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptSectionContribution {
    plugin_id: PluginId,
    generation: Generation,
    id: String,
    priority: i64,
    text: String,
}

impl PromptSectionContribution {
    /// Returns the package identity that contributed the section.
    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    /// Returns the activation generation that owns the contribution.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the stable section id declared by the package.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the deterministic order key declared by the package.
    pub const fn priority(&self) -> i64 {
        self.priority
    }

    /// Returns the bounded UTF-8 text contributed by the section callback.
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// The deterministic ordered result of one prompt-section collection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptCollection {
    sections: Vec<PromptSectionContribution>,
}

impl PromptCollection {
    /// Returns the ordered sections; each section's plugin generation was live
    /// when its contribution was accepted.
    pub fn sections(&self) -> &[PromptSectionContribution] {
        &self.sections
    }

    /// Consumes the collection and returns its ordered sections.
    pub fn into_sections(self) -> Vec<PromptSectionContribution> {
        self.sections
    }

    /// Returns the total UTF-8 byte length of the collected section texts.
    pub fn total_bytes(&self) -> usize {
        self.sections.iter().map(|section| section.text.len()).sum()
    }
}

/// A request to invoke one backend-hook chain of a live app instance.
///
/// The host selects the hook name and one closed [`BackendHookMode`]; only
/// active registrations whose name and mode match run. Callbacks run on their
/// owning realm owner threads in deterministic order: ascending priority, then
/// ascending plugin identity, then registration order.
#[derive(Clone, Debug)]
pub struct BackendHookRequest {
    name: String,
    mode: BackendHookMode,
    payload: HostValue,
    cancellation: Option<Cancellation>,
}

impl BackendHookRequest {
    /// Creates a request for one hook name, mode and bounded payload.
    pub fn new(name: impl Into<String>, mode: BackendHookMode, payload: HostValue) -> Self {
        Self {
            name: name.into(),
            mode,
            payload,
            cancellation: None,
        }
    }

    /// Attaches a cancellation token observed before and between hook
    /// callbacks and propagated to the callbacks' Rust-owned call contexts.
    pub fn with_cancellation(mut self, cancellation: Cancellation) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Returns the hook name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the closed dispatch mode.
    pub const fn mode(&self) -> BackendHookMode {
        self.mode
    }

    /// Returns the bounded input payload.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }
}

/// The result of one backend-hook invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct BackendHookReport {
    payload: HostValue,
    invoked: usize,
    stopped: bool,
    failures: Vec<RuntimeError>,
}

impl BackendHookReport {
    /// Returns the final payload after all completed transform or intercept
    /// decisions.
    pub fn payload(&self) -> &HostValue {
        &self.payload
    }

    /// Consumes the report and returns the final payload.
    pub fn into_payload(self) -> HostValue {
        self.payload
    }

    /// Returns the number of handlers that completed successfully.
    pub const fn invoked(&self) -> usize {
        self.invoked
    }

    /// Returns whether an intercept handler stopped the chain.
    pub const fn stopped(&self) -> bool {
        self.stopped
    }

    /// Returns every observe-mode callback failure collected in order.
    ///
    /// A transform or intercept callback failure fails the invocation instead
    /// of being collected here.
    pub fn failures(&self) -> &[RuntimeError] {
        &self.failures
    }
}

pub(crate) async fn collect_prompt_sections(
    instance: &AppInstance,
    request: PromptSectionRequest,
    limits: &ValueLimits,
) -> Result<PromptCollection, RuntimeError> {
    if is_cancelled(request.cancellation.as_ref()) {
        return Err(cancelled_error());
    }
    let context_bytes = validate_host_value(&request.context, limits, 0).map_err(|message| {
        RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("the prompt section context is invalid: {message}"),
        )
    })?;
    if context_bytes > MAX_PROMPT_CONTEXT_BYTES {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("the prompt section context must not exceed {MAX_PROMPT_CONTEXT_BYTES} bytes"),
        ));
    }

    let mut jobs: Vec<(
        PluginId,
        std::sync::Arc<LuaPackageRuntime>,
        freya_lua_host::LuaPromptSectionRegistration,
    )> = Vec::new();
    for (plugin_id, runtime) in instance.active_package_runtimes() {
        for registration in runtime.prompt_section_registrations() {
            jobs.push((plugin_id.clone(), runtime.clone(), registration));
        }
    }
    if jobs.len() > MAX_PROMPT_SECTIONS {
        return Err(extension_rejected(format!(
            "the app instance registered {} prompt sections, above the limit of {MAX_PROMPT_SECTIONS}",
            jobs.len()
        )));
    }
    jobs.sort_by(|left, right| {
        left.2
            .priority
            .cmp(&right.2.priority)
            .then_with(|| left.2.id.cmp(&right.2.id))
            .then_with(|| left.0.as_str().cmp(right.0.as_str()))
    });

    let mut sections = Vec::with_capacity(jobs.len());
    let mut total_bytes = 0usize;
    for (plugin_id, runtime, registration) in jobs {
        if is_cancelled(request.cancellation.as_ref()) {
            return Err(cancelled_error());
        }
        if !runtime.is_active() {
            continue;
        }
        if instance.realm_is_blocked(&plugin_id) {
            return Err(extension_rejected(format!(
                "prompt collection would deadlock against blocked realm {plugin_id}"
            )));
        }
        let context = callback_context(&runtime, request.cancellation.as_ref());
        let result = await_realm_call(
            runtime.call_callback(registration.callback, request.context.clone(), context),
            request.cancellation.as_ref(),
        )
        .await?;
        if !runtime.is_active() {
            continue;
        }
        let HostValue::String(text) = result else {
            return Err(extension_rejected(format!(
                "the prompt section `{}` callback must return a string",
                registration.id
            )));
        };
        if text.len() > MAX_PROMPT_SECTION_BYTES {
            return Err(extension_rejected(format!(
                "the prompt section `{}` text must not exceed {MAX_PROMPT_SECTION_BYTES} bytes",
                registration.id
            )));
        }
        total_bytes = total_bytes.saturating_add(text.len());
        if total_bytes > MAX_PROMPT_TOTAL_BYTES {
            return Err(extension_rejected(format!(
                "the collected prompt sections must not exceed {MAX_PROMPT_TOTAL_BYTES} bytes"
            )));
        }
        sections.push(PromptSectionContribution {
            plugin_id,
            generation: runtime.generation(),
            id: registration.id,
            priority: registration.priority,
            text,
        });
    }
    Ok(PromptCollection { sections })
}

pub(crate) async fn invoke_backend_hook(
    instance: &AppInstance,
    request: BackendHookRequest,
    limits: &ValueLimits,
) -> Result<BackendHookReport, RuntimeError> {
    if request.name.is_empty() || request.name.len() > 128 {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            "the backend hook name must contain between one and 128 bytes",
        ));
    }
    let payload_bytes = validate_host_value(&request.payload, limits, 0).map_err(|message| {
        RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("the backend hook payload is invalid: {message}"),
        )
    })?;
    if payload_bytes > MAX_BACKEND_HOOK_PAYLOAD_BYTES {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!(
                "the backend hook payload must not exceed {MAX_BACKEND_HOOK_PAYLOAD_BYTES} bytes"
            ),
        ));
    }
    if is_cancelled(request.cancellation.as_ref()) {
        return Err(cancelled_error());
    }

    let mut jobs: Vec<(
        PluginId,
        std::sync::Arc<LuaPackageRuntime>,
        freya_lua_host::LuaBackendHookRegistration,
    )> = Vec::new();
    for (plugin_id, runtime) in instance.active_package_runtimes() {
        for registration in
            runtime.backend_hook_registrations(&request.name, lua_hook_mode(request.mode))
        {
            jobs.push((plugin_id.clone(), runtime.clone(), registration));
        }
    }
    if jobs.len() > MAX_BACKEND_HOOK_HANDLERS {
        return Err(extension_rejected(format!(
            "the backend hook `{}` has {} handlers, above the limit of {MAX_BACKEND_HOOK_HANDLERS}",
            request.name,
            jobs.len()
        )));
    }
    jobs.sort_by(|left, right| {
        left.2
            .priority
            .cmp(&right.2.priority)
            .then_with(|| left.0.as_str().cmp(right.0.as_str()))
            .then_with(|| left.2.callback.cmp(&right.2.callback))
    });

    let mut payload = request.payload.clone();
    let mut invoked = 0usize;
    let mut stopped = false;
    let mut failures = Vec::new();
    for (plugin_id, runtime, registration) in jobs {
        if is_cancelled(request.cancellation.as_ref()) {
            return Err(cancelled_error());
        }
        if !runtime.is_active() {
            continue;
        }
        if instance.realm_is_blocked(&plugin_id) {
            return Err(extension_rejected(format!(
                "the backend hook `{}` would deadlock against blocked realm {plugin_id}",
                request.name
            )));
        }
        let arguments = HostValue::map([
            ("name".to_owned(), HostValue::String(request.name.clone())),
            (
                "mode".to_owned(),
                HostValue::String(request.mode.as_str().to_owned()),
            ),
            ("payload".to_owned(), payload.clone()),
            (
                "plugin".to_owned(),
                HostValue::String(plugin_id.as_str().to_owned()),
            ),
            (
                "generation".to_owned(),
                HostValue::String(runtime.generation().to_string()),
            ),
        ]);
        let context = callback_context(&runtime, request.cancellation.as_ref());
        let result = await_realm_call(
            runtime.call_callback(registration.callback, arguments, context),
            request.cancellation.as_ref(),
        )
        .await;
        let value = match result {
            Ok(value) => value,
            Err(error) => match request.mode {
                BackendHookMode::Observe => {
                    if error.code() == RuntimeErrorCode::Cancelled {
                        return Err(error);
                    }
                    failures.push(error);
                    continue;
                }
                BackendHookMode::Transform | BackendHookMode::Intercept => return Err(error),
            },
        };
        if !runtime.is_active() {
            continue;
        }
        match request.mode {
            BackendHookMode::Observe => {
                invoked = invoked.saturating_add(1);
            }
            BackendHookMode::Transform => {
                validate_hook_payload(&value, limits)?;
                payload = value;
                invoked = invoked.saturating_add(1);
            }
            BackendHookMode::Intercept => {
                let decision = parse_hook_decision(value, limits)?;
                if let Some(replacement) = decision.payload {
                    payload = replacement;
                }
                invoked = invoked.saturating_add(1);
                if decision.stop {
                    stopped = true;
                    break;
                }
            }
        }
    }
    Ok(BackendHookReport {
        payload,
        invoked,
        stopped,
        failures,
    })
}

fn lua_hook_mode(mode: BackendHookMode) -> LuaBackendHookMode {
    match mode {
        BackendHookMode::Observe => LuaBackendHookMode::Observe,
        BackendHookMode::Transform => LuaBackendHookMode::Transform,
        BackendHookMode::Intercept => LuaBackendHookMode::Intercept,
    }
}

struct HookDecision {
    stop: bool,
    payload: Option<HostValue>,
}

fn parse_hook_decision(
    value: HostValue,
    limits: &ValueLimits,
) -> Result<HookDecision, RuntimeError> {
    let HostValue::Map(fields) = value else {
        return Err(extension_rejected(
            "an intercept hook callback must return a table with only stop and payload fields",
        ));
    };
    let mut stop = false;
    let mut payload = None;
    for (key, value) in fields {
        match key.as_str() {
            "stop" => match value {
                HostValue::Bool(value) => stop = value,
                _ => {
                    return Err(extension_rejected(
                        "an intercept hook `stop` field must be a boolean",
                    ))
                }
            },
            "payload" => {
                validate_hook_payload(&value, limits)?;
                payload = Some(value);
            }
            other => {
                return Err(extension_rejected(format!(
                    "unknown intercept hook decision field `{other}`; allowed fields are stop and payload"
                )))
            }
        }
    }
    Ok(HookDecision { stop, payload })
}

fn validate_hook_payload(value: &HostValue, limits: &ValueLimits) -> Result<(), RuntimeError> {
    let bytes = validate_host_value(value, limits, 0).map_err(|message| {
        extension_rejected(format!("the backend hook payload is invalid: {message}"))
    })?;
    if bytes > MAX_BACKEND_HOOK_PAYLOAD_BYTES {
        return Err(extension_rejected(format!(
            "the backend hook payload must not exceed {MAX_BACKEND_HOOK_PAYLOAD_BYTES} bytes"
        )));
    }
    Ok(())
}

fn callback_context(
    runtime: &LuaPackageRuntime,
    cancellation: Option<&Cancellation>,
) -> CallContext {
    let cancellation = cancellation.cloned().unwrap_or_else(Cancellation::new);
    runtime.callback_context().with_cancellation(cancellation)
}

async fn await_realm_call(
    future: RealmFuture<Result<HostValue, LuaHostError>>,
    cancellation: Option<&Cancellation>,
) -> Result<HostValue, RuntimeError> {
    match cancellation {
        Some(token) if token.is_cancelled() => Err(cancelled_error()),
        Some(token) => {
            let mut future = Box::pin(future);
            let mut wait = Box::pin(token.cancelled());
            std::future::poll_fn(|context| {
                if wait.as_mut().poll(context).is_ready() {
                    return Poll::Ready(Err(cancelled_error()));
                }
                match future.as_mut().poll(context) {
                    Poll::Ready(result) => Poll::Ready(map_lua_result(result)),
                    Poll::Pending => Poll::Pending,
                }
            })
            .await
        }
        None => map_lua_result(future.await),
    }
}

fn map_lua_result(result: Result<HostValue, LuaHostError>) -> Result<HostValue, RuntimeError> {
    result.map_err(|error| {
        if error.code() == LuaHostErrorCode::Cancelled {
            cancelled_error()
        } else {
            RuntimeError::new(
                RuntimeErrorCode::LuaFailed,
                format!(
                    "a Lua extension callback failed with {}: {}",
                    error.code(),
                    error.message()
                ),
            )
        }
    })
}

pub(crate) fn validate_host_value(
    value: &HostValue,
    limits: &ValueLimits,
    depth: usize,
) -> Result<usize, String> {
    if depth == 0 {
        value
            .validate(limits)
            .map_err(|error| format!("value exceeded limits: {}", error.message()))?;
    }
    if depth > limits.max_depth {
        return Err(format!("nesting exceeded {} levels", limits.max_depth));
    }
    match value {
        HostValue::Null => Ok(1),
        HostValue::Bool(_) => Ok(1),
        HostValue::Integer(_) => Ok(8),
        HostValue::Float(value) => {
            if value.is_finite() {
                Ok(8)
            } else {
                Err("numbers must be finite".to_owned())
            }
        }
        HostValue::String(text) => {
            if text.len() > limits.max_string_bytes {
                Err(format!(
                    "a string exceeded {} bytes",
                    limits.max_string_bytes
                ))
            } else {
                Ok(text.len())
            }
        }
        HostValue::Array(items) => {
            if items.len() > limits.max_items {
                return Err(format!("an array exceeded {} items", limits.max_items));
            }
            let mut total = 2usize;
            for item in items {
                total = total.saturating_add(validate_host_value(item, limits, depth + 1)?);
            }
            Ok(total)
        }
        HostValue::Map(entries) => {
            if entries.len() > limits.max_items {
                return Err(format!("a map exceeded {} entries", limits.max_items));
            }
            let mut total = 2usize;
            for (key, item) in entries {
                if key.len() > limits.max_string_bytes {
                    return Err(format!(
                        "a map key exceeded {} bytes",
                        limits.max_string_bytes
                    ));
                }
                total = total
                    .saturating_add(key.len())
                    .saturating_add(validate_host_value(item, limits, depth + 1)?);
            }
            Ok(total)
        }
    }
}

fn is_cancelled(cancellation: Option<&Cancellation>) -> bool {
    cancellation.is_some_and(Cancellation::is_cancelled)
}

fn cancelled_error() -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorCode::Cancelled,
        "the extension invocation was cancelled",
    )
}

fn extension_rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::ExtensionRejected, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backend_hook_mode_vocabulary_is_closed() {
        assert_eq!(
            BackendHookMode::parse("observe"),
            Some(BackendHookMode::Observe)
        );
        assert_eq!(
            BackendHookMode::parse("transform"),
            Some(BackendHookMode::Transform)
        );
        assert_eq!(
            BackendHookMode::parse("intercept"),
            Some(BackendHookMode::Intercept)
        );
        assert_eq!(BackendHookMode::parse("notify"), None);
    }

    #[test]
    fn host_value_bounds_are_checked_recursively() {
        let limits = ValueLimits::new(1, 2, 4);
        assert!(validate_host_value(&HostValue::String("four".to_owned()), &limits, 0).is_ok());
        assert!(validate_host_value(&HostValue::String("fives".to_owned()), &limits, 0).is_err());
        let deep = HostValue::array([HostValue::array([HostValue::Null])]);
        assert!(validate_host_value(&deep, &limits, 0).is_err());

        let total_values = ValueLimits {
            max_total_values: 2,
            ..ValueLimits::default()
        };
        assert!(validate_host_value(
            &HostValue::array([HostValue::Null, HostValue::Null]),
            &total_values,
            0
        )
        .is_err());
        let total_bytes = ValueLimits {
            max_total_string_bytes: 4,
            ..ValueLimits::default()
        };
        assert!(validate_host_value(
            &HostValue::array([
                HostValue::String("abc".to_owned()),
                HostValue::String("de".to_owned()),
            ]),
            &total_bytes,
            0
        )
        .is_err());
    }
}
