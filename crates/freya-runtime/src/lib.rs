//! Application and run supervision for Freya hosts.
//!
//! This crate owns app installation and lifecycle, app instances, runs,
//! durable event logs, projections, guarded tool dispatch and UI broker
//! authorization. It drives the kernel and the Lua host through their public
//! contracts without accessing Lua state directly.
//!
//! The crate is UI-independent: Tauri, WebView, DOM and terminal-rendering
//! types do not belong here. Desktop and terminal adapters consume the same
//! runtime contracts. It may depend on `freya-kernel` and `freya-lua-host`.
//!
//! The crate currently contains no runtime API. It establishes the workspace
//! boundary and the dependency direction that later milestones implement.
