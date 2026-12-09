//! The Lua 5.4 execution host and the only bridge between Rust authority and
//! Lua application behaviour.
//!
//! This crate owns Realm supervision, package and module loading, value
//! conversion, the asynchronous bridge, capability propagation and the Lua
//! SDK. It may depend on `freya-kernel` for plugin and service registration;
//! Lua state never crosses into the kernel, the runtime or the frontend.
//!
//! The crate currently contains no Lua host API. It establishes the workspace
//! boundary and the dependency direction that later milestones implement.
