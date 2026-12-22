//! Raw callback registrations collected while a Lua entry chunk loads.
//!
//! The batch is plain data owned by the realm until a higher layer interprets
//! it. UI view and action descriptors, prompt-section descriptors, backend-hook
//! descriptors and scoped event subscriptions are staged here with the rest of
//! the batch, so a failed load drops them together and never leaves a
//! half-staged contribution behind.

/// One registered Lua callback identity. It is meaningful only inside the
/// realm that allocated it.
pub type CallbackId = u64;

/// The closed dispatch mode vocabulary of a scoped Lua event subscription.
///
/// The spellings match the kernel event dispatch modes: `notify` observes
/// without changing the payload, `transform` replaces the payload for later
/// handlers and `intercept` may replace the payload and stop the chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LuaEventMode {
    /// Observe the payload without replacing it.
    Notify,
    /// Replace the payload passed to later handlers.
    Transform,
    /// Replace the payload and optionally stop the chain.
    Intercept,
}

impl LuaEventMode {
    /// Returns the stable lowercase wire spelling of the mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Notify => "notify",
            Self::Transform => "transform",
            Self::Intercept => "intercept",
        }
    }

    /// Parses the closed lowercase mode vocabulary.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "notify" => Some(Self::Notify),
            "transform" => Some(Self::Transform),
            "intercept" => Some(Self::Intercept),
            _ => None,
        }
    }
}

/// The closed scope vocabulary of a scoped Lua event subscription or emission.
///
/// The Lua host never names a kernel scope identity. `Instance` binds to the
/// live app instance resolved from the Rust-owned caller identity and covers
/// the instance scope subtree; `Local` binds to the calling activation's
/// private scope and is visible only inside that activation. No Lua-supplied
/// scope identity can name another instance, package or generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LuaEventScope {
    /// The calling app instance scope and its descendants.
    Instance,
    /// The calling activation's private scope.
    Local,
}

impl LuaEventScope {
    /// Returns the stable lowercase wire spelling of the scope.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Instance => "instance",
            Self::Local => "local",
        }
    }

    /// Parses the closed lowercase scope vocabulary.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "instance" => Some(Self::Instance),
            "local" => Some(Self::Local),
            _ => None,
        }
    }
}

/// The closed dispatch mode vocabulary of a backend hook registration.
///
/// `observe` runs for its side effects and cannot replace the payload;
/// `transform` returns the replacement payload for later handlers; `intercept`
/// returns a decision carrying an optional replacement payload and stop flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LuaBackendHookMode {
    /// Observe the payload without replacing it.
    Observe,
    /// Replace the payload passed to later handlers.
    Transform,
    /// Replace the payload and optionally stop the chain.
    Intercept,
}

impl LuaBackendHookMode {
    /// Returns the stable lowercase wire spelling of the mode.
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

/// The inclusive range a registration priority may use.
///
/// Priorities are deterministic ordering keys, not timestamps or scores;
/// registrations outside the range fail closed with `REGISTRATION_INVALID`.
pub const MAX_REGISTRATION_PRIORITY: i64 = 1_000_000;

/// Maximum number of staged registrations one package entry load may record.
///
/// The bound covers every staged registration kind together: services,
/// commands, tools, UI views, UI actions, event subscriptions, prompt sections
/// and backend hooks. Exceeding it rejects the load with
/// `REGISTRATION_INVALID` and rolls back the staged batch and its callbacks.
pub const MAX_REGISTRATIONS_PER_LOAD: usize = 256;

/// One named callback registration recorded during a package entry load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaCallbackRegistration {
    /// The service, event or command name declared in Lua.
    pub name: String,
    /// The realm-local callback identity.
    pub callback: CallbackId,
}

/// One scoped live event subscription recorded during a package entry load.
///
/// The subscription is staged as data. The runtime maps the closed mode and
/// scope vocabulary to the kernel event key and subscription scope derived
/// from the live activation identity; Lua never supplies a scope identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaEventRegistration {
    /// The event name declared in Lua.
    pub name: String,
    /// The closed dispatch mode declared in Lua.
    pub mode: LuaEventMode,
    /// The closed scope selection declared in Lua.
    pub scope: LuaEventScope,
    /// The realm-local callback identity.
    pub callback: CallbackId,
}

/// One prompt-section registration recorded during a package entry load.
///
/// Prompt sections are ordered by ascending priority (smaller numbers first)
/// and then by ascending stable section id. A runtime additionally breaks
/// ties across packages by plugin identity. The section contribution is the
/// callback's bounded text result when the host collects prompt sections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaPromptSectionRegistration {
    /// The stable section identifier declared in Lua.
    pub id: String,
    /// The deterministic order key; defaults to zero.
    pub priority: i64,
    /// The realm-local callback identity.
    pub callback: CallbackId,
}

/// One backend-hook registration recorded during a package entry load.
///
/// Hooks are ordered by ascending priority (smaller numbers first), then by
/// owning plugin identity and registration order. A host selects one closed
/// mode and hook name when it invokes the chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaBackendHookRegistration {
    /// The backend hook name declared in Lua.
    pub name: String,
    /// The closed dispatch mode declared in Lua.
    pub mode: LuaBackendHookMode,
    /// The deterministic order key; defaults to zero.
    pub priority: i64,
    /// The realm-local callback identity.
    pub callback: CallbackId,
}

/// One purr-kit-neutral tool registration recorded during a package entry load.
#[derive(Clone, Debug, PartialEq)]
pub struct LuaToolRegistration {
    /// The tool name declared in Lua.
    pub name: String,
    /// The tool description declared in Lua.
    pub description: String,
    /// The JSON schema value converted from the Lua input schema table.
    pub input_schema: serde_json::Value,
    /// The realm-local callback identity.
    pub callback: CallbackId,
}

/// One UI view registration recorded during a package entry load.
///
/// The slot is the validated `ui/v1` slot spelling (`main`, `sidebar`, `panel`
/// or `status`), kept as text so the Lua host does not depend on runtime UI
/// types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaViewRegistration {
    /// The view id declared in Lua.
    pub id: String,
    /// The authorized semantic UI slot declared in the view options.
    pub slot: String,
    /// The optional view title declared in the view options.
    pub title: Option<String>,
    /// The realm-local view callback identity.
    pub callback: CallbackId,
}

/// One UI action registration recorded during a package entry load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaUiActionRegistration {
    /// The view id the action belongs to.
    pub view_id: String,
    /// The action name declared in Lua.
    pub name: String,
    /// The realm-local action callback identity.
    pub callback: CallbackId,
}

/// Everything one package entry registered while its chunk executed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LuaRegistrations {
    /// Services registered with `freya.context.register_service`.
    pub services: Vec<LuaCallbackRegistration>,
    /// Scoped events registered with `freya.events.on` or
    /// `freya.events.subscribe`.
    pub events: Vec<LuaEventRegistration>,
    /// Prompt sections registered with `freya.prompt.register`.
    pub prompt_sections: Vec<LuaPromptSectionRegistration>,
    /// Backend hooks registered with `freya.hooks.register`.
    pub hooks: Vec<LuaBackendHookRegistration>,
    /// Tools registered with `freya.tools.register`.
    pub tools: Vec<LuaToolRegistration>,
    /// Commands registered with `freya.app.command`.
    pub commands: Vec<LuaCallbackRegistration>,
    /// UI views registered with `freya.ui.view`.
    pub views: Vec<LuaViewRegistration>,
    /// UI actions registered with `freya.ui.action`.
    pub actions: Vec<LuaUiActionRegistration>,
}

impl LuaRegistrations {
    /// Returns the total number of staged registrations across every kind.
    pub fn registration_count(&self) -> usize {
        self.services.len()
            + self.events.len()
            + self.prompt_sections.len()
            + self.hooks.len()
            + self.tools.len()
            + self.commands.len()
            + self.views.len()
            + self.actions.len()
    }
}
