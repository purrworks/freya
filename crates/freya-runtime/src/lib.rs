//! Application and run supervision for Freya hosts.
//!
//! The runtime owns app instances, runs and the composition root that binds
//! the kernel, the Lua host and purr-kit. It is UI-independent: Tauri, WebView,
//! DOM and terminal-rendering types do not belong here.
//!
//! The implemented vertical slice starts an app package and ordered private
//! plugin packages in their own kernel scope, runs Lua commands with a
//! [`CallContext`], dispatches model and tool calls
//! through purr-kit, publishes live run events and removes every registration
//! when an instance stops. Durable event logs, projections, jobs, subagents,
//! frontend brokers and the full profile system remain later milestones.

mod dispatcher;
mod error;
mod executor;
mod identity;
mod runtime;

pub use error::{RuntimeError, RuntimeErrorCode};
pub use freya_lua_host::{CallContext, HostValue};
pub use identity::{AppInstanceId, RunId};
pub use runtime::{AppStopReport, RunFuture, RunHandle, RunOutcome, Runtime, RuntimeHandle};
