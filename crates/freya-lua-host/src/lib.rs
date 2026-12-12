//! The Lua 5.4 execution host and the only bridge between Rust authority and
//! Lua application behaviour.
//!
//! This crate owns Realm supervision, package loading, bounded value
//! conversion, the asynchronous realm command queue and the minimal Lua SDK.
//! It may depend on `freya-kernel` for plugin and service registration; Lua
//! state never crosses into the kernel, the runtime or the frontend.
//!
//! The implemented slice is deliberately narrow:
//!
//! - one App Managed Lua 5.4 realm per plugin activation on a dedicated owner
//!   thread with a bounded command queue and notification-based completion;
//! - an explicit standard-library whitelist limited to `table`, `string`,
//!   `math` and `utf8`, with the ambient `dofile`, `loadfile`, `load`,
//!   `require`, `collectgarbage` and `print` entries removed, plus an
//!   instruction hook and a memory limit; no `coroutine` library or async
//!   continuation is exposed;
//! - [`HostValue`] conversion that rejects cycles, mixed or sparse tables,
//!   non-finite numbers, functions and userdata;
//! - [`LuaPackage`] and [`LuaPluginFactory`], which mount a runtime-named Lua
//!   package as a kernel plugin in a target scope;
//! - `freya.context.register_service`, `freya.events.on`,
//!   `freya.tools.register`, `freya.tools.invoke`, `freya.llm.generate` and
//!   `freya.app.command`;
//! - [`LuaToolSource`], the purr-kit source that makes Lua tools visible to a
//!   registry and removes them when their activation is revoked.

mod bridge;
mod error;
mod package;
mod plugin;
mod realm;
mod sdk;
mod tool;
mod value;

pub use bridge::{CallContext, HostDispatcher, HostLlmRequest, HostLlmResponse, HostToolCall};
pub use error::{LuaHostError, LuaHostErrorCode};
pub use package::{LuaPackage, PackageSource};
pub use plugin::{LuaHost, LuaPackageRuntime, LuaPluginFactory, LuaService, LUA_HOST_ADAPTER};
pub use realm::{RealmFuture, RealmHandle, RealmLimits};
pub use tool::LuaToolSource;
pub use value::{HostValue, ValueLimits};
