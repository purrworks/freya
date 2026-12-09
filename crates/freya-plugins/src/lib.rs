//! Replaceable Rust capability adapters for Freya.
//!
//! This crate is the home for provider, tool, sandbox, storage, HTTP and
//! process adapters implemented as kernel plugins. Shipping an adapter here
//! does not make it privileged: every adapter is registered and revoked
//! through `freya-kernel`, and application policy remains in Lua apps and
//! plugins.
//!
//! The crate currently contains no capability adapter. It establishes the
//! workspace boundary and the dependency direction that later milestones
//! implement.
