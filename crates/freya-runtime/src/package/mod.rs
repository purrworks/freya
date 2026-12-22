//! Package discovery, manifest binding, bundle assembly and host-owned
//! installation.
//!
//! This module turns repository package directories into validated, owned
//! package descriptors without executing Lua or package code:
//!
//! - [`discover_packages`] and [`discover_repository_packages`] scan
//!   configured package roots deterministically, parse and validate each
//!   `manifest/v1` [`PackageManifest`](crate::manifest::PackageManifest),
//!   confine each entry under its canonical package root, apply the shared
//!   bounded package tree walker and hidden-entry policy, reject symlink,
//!   stray-file, layout, duplicate and malformed package states fail-closed
//!   and bind each manifest into a runtime
//!   [`LuaPackage`](crate::LuaPackage);
//! - [`DiscoveredPackages::assemble_bundle`] and
//!   [`DiscoveredPackages::app_bundles`] build a launchable [`AppBundle`]:
//!   exactly one `app` package plus the private `plugin` packages its required
//!   service graph needs in deterministic provider-before-dependent order;
//! - skill packages are discoverable as metadata only and are rejected as
//!   launch or mount targets until a skill runtime exists;
//! - [`PackageStore`] installs and uninstalls validated local package
//!   directories under one configured package root with bounded source
//!   validation, hidden staging, atomic commit, replace policy rollback and
//!   per-root mutation serialization;
//! - [`LuaRocksAdapter`] composes a [`PackageStore`] with an explicit
//!   host-approved [`LuaRocksRunner`] seam for normalized pure-Lua LuaRocks
//!   staging trees, failing closed without a configured runner and rejecting
//!   native modules, bytecode, rockspecs, symlinks and path escapes.
//!
//! Discovery, binding and installation read manifests, paths and Lua source
//! text only. They execute no package code, start no realm and grant no
//! capability. Manifest capability declarations stay requests, and the host
//! launcher label, config schema and UI declaration stay plain owned manifest
//! metadata.

mod bundle;
mod discovery;
mod install;
mod luarocks;

pub use bundle::AppBundle;
pub(crate) use discovery::validate_package_directory;
pub use discovery::{
    discover_packages, discover_repository_packages, repository_package_roots, DiscoveredPackage,
    DiscoveredPackages, PACKAGE_MANIFEST_FILE, PACKAGE_ROOT_README, REPOSITORY_PACKAGE_ROOTS,
};
pub use install::{InstalledPackage, PackageInstallLimits, PackageReplacePolicy, PackageStore};
pub use luarocks::{
    LuaRocksAdapter, LuaRocksError, LuaRocksErrorCode, LuaRocksRequest, LuaRocksRunner,
};
