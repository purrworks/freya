//! Versioned capability requests, effective grants and the Host Capability
//! Broker contract (`capability/v1`).
//!
//! This module defines the runtime-owned capability authority model. A
//! [`CapabilityRequest`] and [`CapabilityDeclaration`] are plain data a package
//! manifest or configuration declares; they never grant authority. Only a
//! host approval through [`HostCapabilityBroker::approve`] records an effective
//! [`CapabilityGrant`] for a [`CapabilitySubject`] bound to an app package, app
//! instance, plugin, activation generation and kernel scope.
//!
//! [`HostCapabilityBroker`] owns declared requests and approved grants in
//! runtime state, checks requests fail-closed with stable
//! [`RuntimeErrorCode`](crate::RuntimeErrorCode) codes, and revokes authority
//! by subject, plugin, scope or instance when an activation unloads, reloads
//! or an app instance stops. A [`CallContext`](freya_lua_host::CallContext)
//! identifies the caller only: it never carries grants, capability objects or
//! OS handles, and the Lua host never depends on these types. Grants stay in
//! the runtime and a [`CapabilityGrant`] returned by a check is plain decision
//! data, not an OS capability.
//!
//! [`ToolCapabilityPath`] records the required separation between source-listed
//! Lua app tools, which are authorized by the guarded tool dispatcher through
//! the Host Capability Broker, and explicitly trusted local tools, which may use
//! a direct purr-kit `Binding` through a static `CapabilitySlot` whitelist. The
//! two paths are never mixed.
//!
//! The closed vocabulary covers the documented manifest examples and method
//! boundaries: app-private storage scopes (`app`, `instance`), exact network
//! hosts, process execution, host-resolved local asset access, model provider
//! calls and guarded tool calls. The runtime owns one broker in runtime state,
//! consults it from the guarded tool dispatcher for `ToolCall` grants, on
//! every `freya.storage` operation for the exact `Storage(scope)` request, on
//! every `freya.network` request for the exact `Network(host)` request and on
//! every `freya.process` run for `Process`, and revokes subjects and issued
//! storage, network and process accesses on plugin unload/reload, scope close,
//! instance stop/abort, host revocation and runtime drop. Parsed manifest
//! capability declarations are bound to live activation subjects as requests
//! during activation and still require host approval. Lua model-call broker
//! enforcement and runtime/Lua wiring for the replaceable sandbox capability
//! adapter remain later milestones, while the app-private storage, network and
//! process adapters are wired into the runtime broker and lifecycle.

mod authority;
mod broker;
mod grant;
mod request;
mod tool;

#[cfg(test)]
mod tests;

pub(crate) use authority::CapabilityAuthority;
pub use broker::{CapabilitySubject, HostCapabilityBroker};
pub use grant::{CapabilityGrant, EffectiveGrants};
pub use request::{
    CapabilityDeclaration, CapabilityRequest, CapabilityVersion, NetworkHost, StorageScope,
};
pub use tool::ToolCapabilityPath;
