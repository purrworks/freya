//! The scoped plugin and service kernel shared by Freya hosts.
//!
//! This crate owns the mechanism that decides which implementations exist,
//! which services they provide and depend on, when their registrations become
//! visible, and how those registrations are revoked. It has no agent, app,
//! run, Lua, purr-kit or Tauri concepts; those capabilities are registered as
//! services by other layers.
//!
//! The crate currently contains no kernel API. It establishes the workspace
//! boundary and the dependency direction that later milestones implement.
