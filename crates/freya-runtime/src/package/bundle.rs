//! Deterministic app bundle assembly over discovered packages.
//!
//! A launchable bundle contains exactly one `app` package plus the
//! app-private `plugin` packages its required service graph needs. Required
//! service names are resolved against the discovered catalog, plugins are
//! included transitively and ordered provider before dependent, optional
//! requirements never pull packages into a bundle, and skill packages stay
//! metadata-only and are never mounted as code. Ambiguous or missing
//! providers, app-to-app dependencies, skill providers and dependency cycles
//! fail closed with structured errors.

use std::collections::BTreeSet;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::lua::LuaPackage;
use crate::manifest::{PackageId, PackageKind};

use super::discovery::{DiscoveredPackage, DiscoveredPackages};

/// One validated launchable app bundle.
///
/// The bundle owns the app package descriptor and its private plugin package
/// descriptors in deterministic provider-before-dependent order. It carries
/// pure owned package data; starting the bundle still goes through
/// [`RuntimeHandle::start_app`](crate::RuntimeHandle::start_app), which keeps
/// its App Managed trust-mode and manifest kind checks.
#[derive(Clone, Debug)]
pub struct AppBundle {
    app: DiscoveredPackage,
    plugins: Vec<DiscoveredPackage>,
}

impl AppBundle {
    /// Returns the launchable app package descriptor.
    pub fn app(&self) -> &DiscoveredPackage {
        &self.app
    }

    /// Returns the app package identity.
    pub fn app_id(&self) -> &PackageId {
        self.app.id()
    }

    /// Returns the host launcher label from the app manifest metadata.
    pub fn launcher_title(&self) -> &str {
        self.app.launcher_title()
    }

    /// Returns the manifest-bound app Lua package.
    pub fn app_package(&self) -> &LuaPackage {
        self.app.lua_package()
    }

    /// Returns the private plugin descriptors in provider-before-dependent
    /// order.
    pub fn plugins(&self) -> &[DiscoveredPackage] {
        &self.plugins
    }

    /// Returns cloned private plugin Lua packages in launch order.
    pub fn plugin_packages(&self) -> Vec<LuaPackage> {
        self.plugins
            .iter()
            .map(|plugin| plugin.lua_package().clone())
            .collect()
    }

    /// Returns the app and private plugin Lua packages ready for
    /// [`RuntimeHandle::start_app`](crate::RuntimeHandle::start_app).
    pub fn launch_packages(&self) -> (LuaPackage, Vec<LuaPackage>) {
        (self.app_package().clone(), self.plugin_packages())
    }
}

impl DiscoveredPackages {
    /// Assembles the launchable bundle for one discovered app package.
    ///
    /// The app package must exist and have kind `app`. Every required service
    /// is resolved against the discovered catalog: a service provided by the
    /// app itself or by exactly one `plugin` package is satisfied, the plugin
    /// is added transitively and ordered after its own providers, and optional
    /// requirements are never pulled into the bundle. A missing or ambiguous
    /// provider, a provider that is another `app` package, a provider that is
    /// a `skill` package or a required-service cycle fails closed.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::PackageNotFound`] when `app_id` is not in
    /// the catalog, [`RuntimeErrorCode::PackageNotLaunchable`] when the target
    /// or a required provider is a non-launchable `plugin` or `skill`, and
    /// [`RuntimeErrorCode::PackageBundleInvalid`] for missing or ambiguous
    /// providers, app-to-app dependencies and dependency cycles.
    pub fn assemble_bundle(&self, app_id: &PackageId) -> Result<AppBundle, RuntimeError> {
        let app = match self.get(app_id) {
            Some(package) => package,
            None => return Err(package_not_found(app_id)),
        };
        if app.kind() != PackageKind::App {
            return Err(RuntimeError::new(
                RuntimeErrorCode::PackageNotLaunchable,
                format!(
                    "package `{app_id}` has kind `{}`; only `app` packages are launchable",
                    app.kind()
                ),
            ));
        }
        let mut assembly = BundleAssembly {
            catalog: self,
            root_app: app_id,
            visiting: Vec::new(),
            done: BTreeSet::new(),
            plugins: Vec::new(),
        };
        assembly.visit(app_id)?;
        Ok(AppBundle {
            app: app.clone(),
            plugins: assembly.plugins,
        })
    }

    /// Assembles one bundle for every discovered `app` package.
    ///
    /// Bundles are returned in ascending app package id order. Every app
    /// bundle must assemble successfully; the first broken bundle fails the
    /// whole call fail-closed.
    ///
    /// # Errors
    ///
    /// Returns the first [`RuntimeErrorCode::PackageBundleInvalid`] or
    /// [`RuntimeErrorCode::PackageNotLaunchable`] failure in ascending app
    /// package id order.
    pub fn app_bundles(&self) -> Result<Vec<AppBundle>, RuntimeError> {
        let mut bundles = Vec::new();
        for package in self.packages() {
            if package.kind() == PackageKind::App {
                bundles.push(self.assemble_bundle(package.id())?);
            }
        }
        Ok(bundles)
    }
}

struct BundleAssembly<'a> {
    catalog: &'a DiscoveredPackages,
    root_app: &'a PackageId,
    visiting: Vec<PackageId>,
    done: BTreeSet<PackageId>,
    plugins: Vec<DiscoveredPackage>,
}

impl BundleAssembly<'_> {
    fn visit(&mut self, package_id: &PackageId) -> Result<(), RuntimeError> {
        if self.done.contains(package_id) {
            return Ok(());
        }
        if self.visiting.iter().any(|id| id == package_id) {
            return Err(cycle_error(&self.visiting, package_id));
        }
        let package = match self.catalog.get(package_id) {
            Some(package) => package.clone(),
            None => return Err(package_not_found(package_id)),
        };
        self.visiting.push(package_id.clone());
        for required in package.manifest().requires() {
            if package.manifest().provides().contains(required) {
                continue;
            }
            let providers: Vec<&DiscoveredPackage> = self
                .catalog
                .packages()
                .iter()
                .filter(|candidate| candidate.manifest().provides().contains(required))
                .collect();
            if providers.is_empty() {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::PackageBundleInvalid,
                    format!(
                        "package `{package_id}` requires service `{required}` but no discovered package provides it"
                    ),
                ));
            }
            if providers.len() > 1 {
                let provider_ids = providers
                    .iter()
                    .map(|provider| provider.id().as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(RuntimeError::new(
                    RuntimeErrorCode::PackageBundleInvalid,
                    format!(
                        "service `{required}` required by package `{package_id}` has multiple discovered providers: {provider_ids}"
                    ),
                ));
            }
            let provider_id = providers[0].id().clone();
            let provider_kind = providers[0].kind();
            if &provider_id == package_id {
                continue;
            }
            if &provider_id == self.root_app {
                let mut chain: Vec<String> = self
                    .visiting
                    .iter()
                    .map(|id| id.as_str().to_owned())
                    .collect();
                chain.push(provider_id.as_str().to_owned());
                return Err(RuntimeError::new(
                    RuntimeErrorCode::PackageBundleInvalid,
                    format!(
                        "the app package assembly contains a required-service cycle: {}",
                        chain.join(" -> ")
                    ),
                ));
            }
            match provider_kind {
                PackageKind::Plugin => self.visit(&provider_id)?,
                PackageKind::App => {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::PackageBundleInvalid,
                        format!(
                            "package `{package_id}` requires service `{required}` provided by app package `{provider_id}`; an app bundle contains exactly one app package"
                        ),
                    ));
                }
                PackageKind::Skill => {
                    return Err(RuntimeError::new(
                        RuntimeErrorCode::PackageNotLaunchable,
                        format!(
                            "package `{package_id}` requires service `{required}` provided by skill package `{provider_id}`; skill packages are metadata-only and cannot be mounted as code until a skill runtime exists"
                        ),
                    ));
                }
            }
        }
        let _popped = self.visiting.pop();
        let _inserted = self.done.insert(package_id.clone());
        if package_id != self.root_app {
            self.plugins.push(package);
        }
        Ok(())
    }
}

fn package_not_found(app_id: &PackageId) -> RuntimeError {
    RuntimeError::new(
        RuntimeErrorCode::PackageNotFound,
        format!("package `{app_id}` is not present in the discovered package catalog"),
    )
}

fn cycle_error(visiting: &[PackageId], repeated: &PackageId) -> RuntimeError {
    let mut chain: Vec<String> = visiting.iter().map(|id| id.as_str().to_owned()).collect();
    chain.push(repeated.as_str().to_owned());
    RuntimeError::new(
        RuntimeErrorCode::PackageBundleInvalid,
        format!(
            "the app package assembly contains a required-service cycle: {}",
            chain.join(" -> ")
        ),
    )
}
