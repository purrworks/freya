//! purr-kit tool and source adapters for Lua package callbacks.
//!
//! A source-listed Lua tool declares no purr-kit capability: its authority is
//! the runtime's guarded dispatcher, not a `Binding`. The registry still owns
//! the listing, call routing and refresh semantics.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use freya_kernel::{Generation, PluginId};
use purr_kit::message::{Content, ToolArguments, ToolDefinition, ToolName};
use purr_kit::tool::{Binding, Source, Tool};
use purr_kit::{Error, ErrorKind};

use freya_lua_host::{
    CallContext, CallbackId, HostValue, LuaHostError, LuaHostErrorCode, ValueLimits,
};

use crate::capability::ToolCapabilityPath;
use crate::lua::plugin::LuaPackageRuntime;
use crate::tool::ToolInputSchema;

/// One Lua callback exposed as a purr-kit tool.
pub(crate) struct LuaTool {
    definition: ToolDefinition,
    runtime: Arc<LuaPackageRuntime>,
    callback: CallbackId,
    active: AtomicBool,
    context: CallContext,
    value_limits: ValueLimits,
}

impl LuaTool {
    /// Creates a tool endpoint.
    ///
    /// A definition that is not a valid purr-kit tool is rejected before the
    /// endpoint exists.
    pub(crate) fn new(
        definition: ToolDefinition,
        runtime: Arc<LuaPackageRuntime>,
        callback: CallbackId,
        context: CallContext,
        value_limits: ValueLimits,
    ) -> Result<Self, LuaHostError> {
        definition.validate().map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::RegistrationInvalid,
                format!("a Lua tool definition is invalid: {error}"),
            )
        })?;
        ToolInputSchema::parse(&definition.input_schema).map_err(|error| {
            LuaHostError::new(
                LuaHostErrorCode::RegistrationInvalid,
                format!("a Lua tool input schema is unsupported or malformed: {error}"),
            )
        })?;
        Ok(Self {
            definition,
            runtime,
            callback,
            active: AtomicBool::new(true),
            context,
            value_limits,
        })
    }

    /// Stops accepting new calls. Already running calls finish in the realm.
    pub(crate) fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
    }

    /// Returns whether this tool may appear in a source listing.
    ///
    /// A tool registered while its activation is still loading stays staged:
    /// the source only lists it after the kernel commits the activation. A
    /// tool whose activation failed, was replaced or was revoked stays hidden.
    pub(crate) fn is_listed(&self) -> bool {
        self.active.load(Ordering::Acquire) && self.runtime.is_active()
    }

    fn ensure_active(&self) -> Result<(), Error> {
        if self.active.load(Ordering::Acquire) && !self.runtime.is_deactivated() {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::Cancelled,
                "the Lua tool is no longer registered",
            ))
        }
    }
}

#[async_trait]
impl Tool for LuaTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn needs(&self) -> &'static [purr_kit::tool::CapabilitySlot] {
        ToolCapabilityPath::BrokerMediated.direct_binding_slots()
    }

    async fn execute(
        &self,
        _binding: Binding<'_>,
        arguments: &ToolArguments,
    ) -> purr_kit::Result<Content> {
        self.ensure_active()?;
        if self.runtime.is_on_owner_thread() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "a Lua tool cannot be invoked reentrantly from its own realm",
            ));
        }
        let arguments =
            HostValue::from_json_str(arguments.raw(), &self.value_limits).map_err(tool_error)?;
        let result = self
            .runtime
            .call_callback(self.callback, arguments, self.context.clone())
            .await
            .map_err(tool_error)?;
        let text = serde_json::to_string(&result.to_json()).map_err(|error| {
            Error::new(
                ErrorKind::Internal,
                format!("a Lua tool result is not valid JSON: {error}"),
            )
        })?;
        Ok(Content::text(text))
    }
}

/// The tools one Lua package contributes to a purr-kit registry.
///
/// One source may hold the tools of several plugin generations in one app
/// scope. A generation's tools are staged here when its package entry loads and
/// become visible only after the kernel commits that activation; a failed
/// activation therefore never replaces the tools of the generation it tried to
/// replace. A listing has at most one tool per name: when a reload publishes a
/// newer generation for a name, that generation answers and the older one stays
/// hidden until its own revocation removes it.
///
/// Revoking a generation makes its tools invisible on the next
/// [`Source::list`], which is what makes an unload observable through
/// [`purr_kit::tool::Registry::refresh`].
pub struct LuaToolSource {
    name: String,
    tools: Mutex<BTreeMap<(Generation, String), Arc<LuaTool>>>,
}

impl LuaToolSource {
    /// Creates an empty source with a stable report name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tools: Mutex::new(BTreeMap::new()),
        }
    }

    /// Adds one tool under its owning generation.
    pub(crate) fn register(&self, generation: Generation, tool: Arc<LuaTool>) {
        let name = tool.definition.name.as_str().to_owned();
        let _previous = lock(&self.tools).insert((generation, name), tool);
    }

    /// Removes every tool owned by `generation` and deactivates held handles.
    pub(crate) fn revoke(&self, generation: Generation) {
        let mut tools = lock(&self.tools);
        let keys = tools
            .keys()
            .filter(|(owner, _)| *owner == generation)
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            if let Some(tool) = tools.remove(&key) {
                tool.deactivate();
            }
        }
    }

    /// Removes every tool in this source.
    pub fn revoke_all(&self) {
        let removed = std::mem::take(&mut *lock(&self.tools));
        for tool in removed.into_values() {
            tool.deactivate();
        }
    }

    /// Returns the definitions currently listed by the source.
    ///
    /// The result follows the same rules as [`Source::list`]: a staged tool
    /// whose activation has not committed is absent, and one tool name appears
    /// at most once even while an older generation drains.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.listed()
            .into_iter()
            .map(|tool| tool.definition.clone())
            .collect()
    }

    /// Returns the plugin that owns the currently listed tool definition.
    ///
    /// The guarded dispatcher uses this identity to mark the calling realm
    /// blocked against the tool owner's realm before a synchronous cross-realm
    /// tool callback wait begins.
    pub(crate) fn owner_plugin(&self, tool: &ToolName) -> Option<PluginId> {
        self.listed()
            .into_iter()
            .find(|candidate| candidate.definition.name == *tool)
            .map(|candidate| candidate.runtime.plugin_id().clone())
    }

    /// Returns whether invoking the listed tool from the current thread would
    /// reenter the tool's own Lua realm.
    ///
    /// The guarded dispatcher checks this before recording or executing a
    /// tool call: a reentrant invocation can never enter the tool callback
    /// and therefore must not be logged as an executed tool fact.
    pub(crate) fn would_reenter(&self, tool: &ToolName) -> bool {
        self.listed()
            .into_iter()
            .find(|candidate| candidate.definition.name == *tool)
            .is_some_and(|candidate| candidate.runtime.is_on_owner_thread())
    }

    /// Returns the source name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the tools a listing may expose right now.
    ///
    /// At most one generation answers to one tool name. The newest listed
    /// generation wins, so a reload never exposes the old and the new
    /// definition side by side while the old activation drains.
    fn listed(&self) -> Vec<Arc<LuaTool>> {
        let tools = lock(&self.tools);
        let mut listed: BTreeMap<String, (Generation, Arc<LuaTool>)> = BTreeMap::new();
        for ((generation, name), tool) in tools.iter() {
            if !tool.is_listed() {
                continue;
            }
            let newer = match listed.get(name) {
                Some((current, _)) => generation > current,
                None => true,
            };
            if newer {
                let _previous = listed.insert(name.clone(), (*generation, Arc::clone(tool)));
            }
        }
        listed
            .into_values()
            .map(|(_, tool)| tool)
            .collect::<Vec<_>>()
    }
}

#[async_trait]
impl Source for LuaToolSource {
    fn name(&self) -> &str {
        &self.name
    }

    async fn list(&self) -> purr_kit::Result<Vec<Arc<dyn Tool>>> {
        Ok(self
            .listed()
            .into_iter()
            .map(|tool| tool as Arc<dyn Tool>)
            .collect())
    }
}

/// Builds the purr-kit definition for a registration batch entry.
pub(crate) fn tool_definition(
    name: &str,
    description: &str,
    input_schema: serde_json::Value,
) -> Result<ToolDefinition, LuaHostError> {
    let name = ToolName::new(name).map_err(|error| {
        LuaHostError::new(
            LuaHostErrorCode::RegistrationInvalid,
            format!("a Lua tool name is invalid: {error}"),
        )
    })?;
    let definition = ToolDefinition {
        name,
        description: description.to_owned(),
        input_schema,
    };
    definition.validate().map_err(|error| {
        LuaHostError::new(
            LuaHostErrorCode::RegistrationInvalid,
            format!("a Lua tool definition is invalid: {error}"),
        )
    })?;
    Ok(definition)
}

fn tool_error(error: LuaHostError) -> Error {
    let kind = match error.code() {
        LuaHostErrorCode::Cancelled | LuaHostErrorCode::RealmClosed => ErrorKind::Cancelled,
        LuaHostErrorCode::ValueInvalid | LuaHostErrorCode::ValueLimitExceeded => ErrorKind::Invalid,
        LuaHostErrorCode::InstructionLimit
        | LuaHostErrorCode::MemoryLimit
        | LuaHostErrorCode::RealmFailed => ErrorKind::Unavailable,
        _ => ErrorKind::Internal,
    };
    Error::new(kind, error.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
