//! Configurable purr-kit inference provider adapter seam.
//!
//! The seam maps a host-owned generic provider/model selection to a real
//! [`purr_kit::inference::Provider`] without placing provider policy in the
//! kernel, runtime, Lua host or presentation adapter:
//!
//! - [`ProviderSelection`] and [`ProviderConfig`] are credential-free host
//!   configuration mirroring the `profile/v1` provider/model reference plus
//!   optional call deadlines.
//! - [`ProviderAdapter`] is the backend seam implemented by a host-configured
//!   provider; the adapter owns credentials, endpoints and transport.
//! - [`ProviderCatalog`] maps validated provider ids to adapters and resolves
//!   a configuration into a [`ConfiguredProvider`] carrying a real purr-kit
//!   provider and its resolved model reference.
//! - [`ProviderCallControl`] optionally supplies cooperative cancellation and a
//!   [`ProviderTimer`], so cancellation and deadlines fail closed instead of
//!   being silently ignored.
//! - [`ScriptedProviderAdapter`] registers a deterministic generator for tests;
//!   it is never a default fallback.

mod catalog;
mod config;
mod control;
mod guard;
mod scripted_adapter;

pub use catalog::{BuiltProvider, ConfiguredProvider, ProviderAdapter, ProviderCatalog};
pub use config::{ProviderConfig, ProviderSelection};
pub use control::{ProviderCallControl, ProviderTimer};
pub use scripted_adapter::ScriptedProviderAdapter;
