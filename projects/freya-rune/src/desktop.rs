//! Desktop composition root for the `freya` executable.
//!
//! This module wires repository package discovery and bundle assembly, profile
//! configuration, the provider catalog, a [`Runtime`], the trusted
//! [`RuneShell`] and the embedded fallback demo app into the `freya` desktop
//! executable. It adds no app-specific semantics to `freya-runtime`: packages
//! come from the repository package roots and declare their own manifest
//! metadata, config schema, service dependencies and semantic UI trees, while
//! the embedded demo below remains a deterministic Lua 5.4 fallback for a
//! desktop with no packaged apps.
//!
//! # Package discovery and launcher composition
//!
//! [`compose_desktop`] scans explicit package roots configured on
//! [`DesktopConfig`] (or [`PACKAGE_ROOTS_ENV`] when
//! [`DesktopConfig::from_env`] is used) or the existing default `bundles/`,
//! `plugins/` and `skills/` package roots under the current working directory.
//! Default candidate bases are evaluated in order (current directory, then
//! executable-adjacent package roots: next to the `freya` executable for the
//! Linux and Windows archive layout, or under the sibling `Resources`
//! directory when the executable lives in a macOS app bundle's `Contents/MacOS`
//! directory): the first candidate with a launchable app wins, malformed
//! discovered packages propagate a structured error, and when no candidate has
//! a launchable app the first valid non-empty root set stays active. Explicit
//! roots and [`PACKAGE_ROOTS_ENV`] keep the highest precedence.
//! Discovery parses and validates `manifest/v1` manifests, confines entries and
//! Lua sources and executes no package code. Every discovered `app` package is
//! assembled into a launchable [`AppBundle`] with its private plugins,
//! host-owned launcher labels use manifest metadata titles, and discovered
//! manifest config schemas feed [`AppConfigSchemas`] so profile app-scoped
//! settings validate. The discovered catalog, bundles and composed
//! [`ShellConfig`] are exposed as owned data on [`DesktopComposition`].
//!
//! When the resolved profile names a default app, composition requires the
//! matching discovered launchable bundle; an unknown, non-app or broken default
//! app fails startup with a structured [`DesktopError`] and never falls back
//! silently. Startup submission goes through
//! [`DesktopComposition::start_default_app`], which enqueues one bounded
//! non-blocking bridge command and never calls or awaits Lua or the runtime on
//! the Rune UI thread. When no packaged app is discovered and no default app is
//! configured, the embedded built-in demo remains the launcher and startup
//! fallback so the existing smoke slice stays green.
//!
//! # Profile and provider composition
//!
//! [`compose_desktop`] loads an optional closed `profile/v1` document from an
//! explicit [`DesktopConfig`] path (or [`PROFILE_PATH_ENV`] when
//! [`DesktopConfig::from_env`] is used by [`run_desktop`]), resolves the active
//! profile layered over [`ProfileDefaults`] into a [`ResolvedProfile`], and
//! keeps the resolved app settings and default app exposed on
//! [`DesktopComposition`]. Profile values are app data and never grant
//! capability authority.
//!
//! When the resolved profile carries a provider/model selection, the
//! composition root maps it into a [`ProviderSelection`] and [`ProviderConfig`],
//! resolves it through its [`ProviderCatalog`] and passes the resulting real
//! purr-kit provider to [`Runtime::new`]. The catalog registers the explicit
//! deterministic [`ScriptedProviderAdapter`] under [`SCRIPTED_PROVIDER_ID`];
//! no network vendor driver is installed yet. A selection naming an
//! unregistered provider or an invalid model fails startup with a structured
//! [`DesktopError`] instead of falling back. When no profile or model selection
//! is configured, the documented fallback is [`Runtime::without_provider`],
//! which rejects model operations with a structured unsupported error instead
//! of fabricating an answer.
//!
//! The executable composes the same public pieces a headless test uses:
//! [`compose_desktop`] produces the runtime, discovered catalog, bundles and
//! resolved profile, [`DesktopComposition::build_shell`] creates [`RuneShell`]
//! with the composed launcher entries and
//! [`DesktopComposition::start_default_app`] submits the startup launch through
//! the bounded bridge command queue. [`build_shell`] and
//! [`start_builtin_demo`] remain the built-in-only convenience entry points.
//! [`run_desktop`] adds the Rune event loop around them. The UI view path only
//! reads the cached [`BridgePresentation`](crate::BridgePresentation) and
//! enqueues [`UiActionRequest`](freya_runtime::UiActionRequest)s with
//! [`UiActionQueue`](crate::UiActionQueue); it never calls or awaits Lua or the
//! runtime.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use freya_capabilities::{
    ConfiguredProvider, ProviderCatalog, ProviderConfig, ProviderSelection, ScriptedGenerator,
    ScriptedProviderAdapter,
};
use freya_runtime::{
    discover_packages, repository_package_roots, AppBundle, AppConfigSchemas, DiscoveredPackages,
    LuaPackage, PackageKind, PackageSource, ProfileConfigAdapter, ProfileDefaults,
    ProfileFileAdapter, ProfileStore, ResolvedProfile, Runtime, RuntimeError, RuntimeErrorCode,
    RuntimeHandle,
};

use crate::bridge::{BridgeConfig, BridgeStartError, BridgeSubmitError};
use crate::shell::{RuneShell, ShellApp, ShellConfig};

/// Package id of the built-in desktop smoke app.
pub const BUILTIN_DEMO_APP_ID: &str = "freya.demo";

/// Contribution id of the built-in desktop smoke app's main view.
pub const BUILTIN_DEMO_VIEW_ID: &str = "freya.demo.main";

/// Title shown in the host launcher for the built-in demo app.
pub const BUILTIN_DEMO_APP_TITLE: &str = "Freya Demo";

/// Environment variable naming the optional `profile/v1` profile document path
/// used by [`DesktopConfig::from_env`] and [`run_desktop`].
///
/// When unset or empty, desktop startup loads no profile document and resolves
/// host defaults alone. When set, the value must name a readable closed
/// `profile/v1` JSON document; a missing or malformed document fails startup
/// with a structured [`DesktopError`] instead of being ignored.
pub const PROFILE_PATH_ENV: &str = "FREYA_PROFILE_PATH";

/// Environment variable naming explicit package root directories for desktop
/// package discovery.
///
/// The value is a platform-separated list of package root directories, the
/// directories that directly contain package directories (for example the
/// repository `bundles/`, `plugins/` or `skills/` roots). When unset or empty,
/// [`DesktopConfig::from_env`] evaluates the existing default `bundles/`,
/// `plugins/` and `skills/` package roots under the current working directory
/// and executable-adjacent roots (next to the executable, or under
/// `Contents/Resources` for a macOS app bundle layout), choosing the first
/// candidate that discovers a launchable app, propagating malformed discovery
/// errors, and retaining the first valid non-empty root set when no candidate
/// has a launchable app. When no candidate has package roots, no packaged app
/// is discovered and the built-in demo fallback remains active.
/// An explicit configured root must exist as a real directory or startup fails
/// with a structured [`DesktopError`].
pub const PACKAGE_ROOTS_ENV: &str = "FREYA_PACKAGE_ROOTS";

/// Provider identifier under which the desktop composition root registers the
/// deterministic scripted adapter.
pub const SCRIPTED_PROVIDER_ID: &str = "scripted";

/// Vendor label the registered scripted adapter uses to form model references.
pub const SCRIPTED_PROVIDER_VENDOR: &str = "scripted";

/// Vendor model string the registered scripted adapter resolves for a selection.
pub const SCRIPTED_PROVIDER_MODEL: &str = "freya.local";

/// Resolved `vendor/name` model reference for the registered scripted adapter.
pub const SCRIPTED_PROVIDER_MODEL_REF: &str = "scripted/freya.local";

/// Deterministic response text returned by the registered scripted adapter.
pub const SCRIPTED_PROVIDER_TEXT: &str = "freya scripted provider response";

/// Process exit code for a desktop shell, profile, provider or demo startup failure.
pub const EXIT_CODE_STARTUP_FAILURE: u8 = 1;

/// Process exit code for a Rune desktop event-loop failure.
pub const EXIT_CODE_EVENT_LOOP_FAILURE: u8 = 2;

/// Embedded Lua 5.4 source of the temporary built-in smoke app.
///
/// It registers one `main` view with a counter button and a controlled text
/// input, plus the two `freya.ui` actions that mutate Lua state and let the
/// runtime re-render and advance the snapshot revision.
const BUILTIN_DEMO_LUA: &str = r#"
local count = 0
local message = ""

freya.ui.view("freya.demo.main", { slot = "main", title = "Freya Demo" }, function()
    return {
        type = "column",
        key = "root",
        label = "Freya desktop demo",
        style = { gap = "medium" },
        children = {
            { type = "text", key = "heading", text = "Freya desktop smoke app" },
            { type = "text", key = "count", text = "Clicks: " .. count },
            {
                type = "button",
                key = "increment",
                label = "Increment",
                action = "increment",
                style = { variant = "primary" }
            },
            { type = "text", key = "echo", text = "Message: " .. message },
            {
                type = "text_input",
                key = "message",
                label = "Message",
                value = message,
                placeholder = "Write a message",
                action = "submit"
            }
        }
    }
end)

freya.ui.action("freya.demo.main", "increment", function(arguments)
    count = count + 1
    return { count = count }
end)

freya.ui.action("freya.demo.main", "submit", function(arguments)
    message = arguments.value or ""
    return { message = message }
end)
"#;

/// Returns the embedded Lua package for the built-in desktop smoke app.
///
/// This is a temporary built-in app for the first desktop smoke slice, not a
/// general package loader or the Chat app. Its package identity, version and
/// inline source are explicit so the composition root and tests agree on the
/// same `main` view and its button and text-input actions.
pub fn builtin_demo_package() -> LuaPackage {
    LuaPackage::new(BUILTIN_DEMO_APP_ID, "1.0.0").with_source(PackageSource::inline(
        BUILTIN_DEMO_LUA,
        "@freya.demo/init.lua",
    ))
}

/// Returns the shell configuration for the `freya` executable.
///
/// The host shell owns the window title, logical size, initial appearance and
/// the launcher entry that can relaunch the built-in demo app after it stops.
pub fn builtin_shell_config() -> ShellConfig {
    ShellConfig::new("Freya", (1024.0, 680.0)).with_app(ShellApp::new(
        BUILTIN_DEMO_APP_TITLE,
        builtin_demo_package(),
    ))
}

/// Builds the trusted Rune shell for the `freya` executable.
///
/// # Errors
///
/// Returns [`BridgeStartError`] when the background bridge command thread
/// cannot be spawned.
pub fn build_shell(runtime: RuntimeHandle) -> Result<RuneShell, BridgeStartError> {
    RuneShell::new(runtime, builtin_shell_config(), BridgeConfig::default())
}

/// Submits the built-in demo app launch to the shell's bounded bridge queue.
///
/// The call is non-blocking: the bridge thread starts the Lua app and publishes
/// its snapshot on the Rune UI thread through `AppHandle::update_if`.
///
/// # Errors
///
/// Returns [`BridgeSubmitError::Full`] when the bounded command queue is full
/// and [`BridgeSubmitError::Closed`] when the bridge has shut down.
pub fn start_builtin_demo(shell: &RuneShell) -> Result<(), BridgeSubmitError> {
    shell
        .controller()
        .start_app(builtin_demo_package(), Vec::new())
}

/// Startup configuration for the desktop composition root.
///
/// `profile_path` is an explicit closed `profile/v1` document path. When it is
/// `None`, no profile document is loaded and [`ProfileDefaults`] resolve
/// alone. When it is `Some`, the file must exist, stay within the profile
/// document limit and decode under the closed `profile/v1` schema; otherwise
/// startup fails with a structured [`DesktopError`] and never silently ignores
/// the configured path. `profile_defaults` stay host-owned generic defaults
/// layered beneath the active profile.
///
/// `package_roots` is an explicit list of package root directories scanned by
/// [`compose_desktop`]. When it is `None`, startup evaluates the existing
/// default `bundles/`, `plugins/` and `skills/` package roots under the current
/// working directory and executable-adjacent roots (next to the executable or
/// under `Contents/Resources` for a macOS app bundle layout), preferring the
/// first candidate with a launchable app, propagating malformed default-root
/// discovery errors, and retaining the first valid non-empty root set when no
/// candidate has a launchable app. When it is `Some`, every configured root
/// must exist as a real
/// package root directory; a missing, malformed or invalid root fails startup
/// instead of silently falling back. Package roots carry manifests, confined
/// entry paths and Lua sources only; discovery executes no package code.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopConfig {
    profile_path: Option<PathBuf>,
    profile_defaults: ProfileDefaults,
    package_roots: Option<Vec<PathBuf>>,
}

impl DesktopConfig {
    /// Creates a configuration with no profile document path, empty host
    /// defaults and default repository package roots.
    pub fn new() -> Self {
        Self {
            profile_path: None,
            profile_defaults: ProfileDefaults::new(),
            package_roots: None,
        }
    }

    /// Sets the explicit `profile/v1` document path to load during startup.
    pub fn with_profile_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.profile_path = Some(path.into());
        self
    }

    /// Sets the host profile defaults layered beneath the active profile.
    pub fn with_profile_defaults(mut self, profile_defaults: ProfileDefaults) -> Self {
        self.profile_defaults = profile_defaults;
        self
    }

    /// Configures one explicit package root directory to scan.
    ///
    /// The directory directly contains package directories, such as a
    /// repository `bundles/` root. It must exist as a real directory when
    /// [`compose_desktop`] runs.
    pub fn with_package_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.package_roots = Some(vec![root.into()]);
        self
    }

    /// Configures explicit package root directories to scan in order.
    ///
    /// Each directory directly contains package directories and must exist as
    /// a real directory when [`compose_desktop`] runs. An empty list scans no
    /// roots and leaves the built-in demo fallback active.
    pub fn with_package_roots<I, P>(mut self, roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.package_roots = Some(roots.into_iter().map(Into::into).collect());
        self
    }

    /// Returns the configured profile document path, if any.
    pub fn profile_path(&self) -> Option<&Path> {
        self.profile_path.as_deref()
    }

    /// Returns the configured host profile defaults.
    pub fn profile_defaults(&self) -> &ProfileDefaults {
        &self.profile_defaults
    }

    /// Returns the explicit package root directories, if configured.
    pub fn package_roots(&self) -> Option<&[PathBuf]> {
        self.package_roots.as_deref()
    }

    /// Builds a startup configuration from [`PROFILE_PATH_ENV`] and
    /// [`PACKAGE_ROOTS_ENV`].
    ///
    /// An unset or empty profile variable leaves the profile path unconfigured
    /// so host defaults resolve alone; a set variable names the profile
    /// document path. An unset or empty package roots variable leaves the
    /// default repository package roots active; a set variable is a
    /// platform-separated list of package root directories. This is the
    /// configuration [`run_desktop`] uses.
    pub fn from_env() -> Self {
        Self {
            profile_path: profile_path_from_env(std::env::var_os(PROFILE_PATH_ENV)),
            profile_defaults: ProfileDefaults::new(),
            package_roots: package_roots_from_env(std::env::var_os(PACKAGE_ROOTS_ENV)),
        }
    }
}

fn profile_path_from_env(value: Option<OsString>) -> Option<PathBuf> {
    value
        .filter(|path| !path.as_os_str().is_empty())
        .map(PathBuf::from)
}

fn package_roots_from_env(value: Option<OsString>) -> Option<Vec<PathBuf>> {
    let value = value?;
    if value.as_os_str().is_empty() {
        return None;
    }
    let roots: Vec<PathBuf> = std::env::split_paths(&value)
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    if roots.is_empty() {
        None
    } else {
        Some(roots)
    }
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Credential-free description of the model provider bound into a desktop
/// runtime.
///
/// The record carries only the stable configured provider id and the resolved
/// `vendor/name` model reference a configured adapter produced. It contains no
/// credential, endpoint, Lua state or frontend handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopProviderBinding {
    provider_id: String,
    model: String,
}

impl DesktopProviderBinding {
    /// Returns the configured provider identifier chosen by the resolved profile.
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// Returns the resolved `vendor/name` model reference for the selection.
    pub fn model(&self) -> &str {
        &self.model
    }
}

/// Composed desktop startup state before a window or bridge is created.
///
/// The composition owns the [`Runtime`] for the lifetime of the desktop session
/// and keeps the discovered package catalog, assembled app bundles, default app
/// bundle, composed host launcher configuration and resolved
/// [`ResolvedProfile`] available to the host. All of these are owned data with
/// no Lua realm, runtime authority or UI handle. A `None` provider binding
/// means the runtime uses the documented provider-less fallback and rejects
/// model operations with a structured unsupported error.
pub struct DesktopComposition {
    runtime: Runtime,
    resolved_profile: ResolvedProfile,
    provider: Option<DesktopProviderBinding>,
    packages: DiscoveredPackages,
    bundles: Vec<AppBundle>,
    default_app_bundle: Option<AppBundle>,
    shell_config: ShellConfig,
    builtin_demo_fallback: bool,
}

impl DesktopComposition {
    /// Returns the composed runtime.
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Returns a lightweight handle to the composed runtime for the shell or a
    /// background bridge.
    pub fn runtime_handle(&self) -> RuntimeHandle {
        self.runtime.handle()
    }

    /// Returns the resolved profile, including merged model selection, default
    /// app and app-scoped settings validated against discovered manifest
    /// schemas.
    pub fn resolved_profile(&self) -> &ResolvedProfile {
        &self.resolved_profile
    }

    /// Returns the configured provider binding, or `None` for the provider-less
    /// fallback.
    pub fn provider(&self) -> Option<&DesktopProviderBinding> {
        self.provider.as_ref()
    }

    /// Returns the discovered package catalog as owned data.
    pub fn packages(&self) -> &DiscoveredPackages {
        &self.packages
    }

    /// Returns every assembled launchable app bundle in ascending app package
    /// id order.
    pub fn bundles(&self) -> &[AppBundle] {
        &self.bundles
    }

    /// Returns the assembled bundle named by the resolved profile default app,
    /// if one is configured.
    pub fn default_app_bundle(&self) -> Option<&AppBundle> {
        self.default_app_bundle.as_ref()
    }

    /// Returns the host launcher shell configuration composed from discovered
    /// app bundles, or the built-in demo launcher entry when no packaged app is
    /// discovered.
    pub fn shell_config(&self) -> &ShellConfig {
        &self.shell_config
    }

    /// Returns whether the embedded built-in demo is the launcher and startup
    /// fallback because no packaged app was discovered.
    pub fn uses_builtin_demo(&self) -> bool {
        self.builtin_demo_fallback
    }

    /// Consumes the composition into its runtime.
    pub fn into_runtime(self) -> Runtime {
        self.runtime
    }

    /// Submits the startup launch for this composition through the shell's
    /// bounded bridge command queue.
    ///
    /// When the resolved profile names a default app, its assembled bundle app
    /// and private plugins are submitted with [`ShellController::start_app`](crate::ShellController::start_app).
    /// When no packaged app was discovered, the embedded built-in demo launch
    /// is submitted instead. When packaged apps exist but no default app is
    /// configured, nothing is launched automatically so the host launcher
    /// remains available.
    ///
    /// The method only enqueues a bounded non-blocking bridge command and never
    /// calls or awaits Lua or the runtime on the Rune UI thread.
    ///
    /// # Errors
    ///
    /// Returns [`DesktopError::DefaultAppLaunch`] when the default bundle launch
    /// command cannot be submitted and [`DesktopError::DemoLaunch`] when the
    /// built-in demo fallback launch cannot be submitted.
    pub fn start_default_app(&self, shell: &RuneShell) -> Result<(), DesktopError> {
        if let Some(bundle) = &self.default_app_bundle {
            let (app, plugins) = bundle.launch_packages();
            return shell
                .controller()
                .start_app(app, plugins)
                .map_err(DesktopError::DefaultAppLaunch);
        }
        if self.builtin_demo_fallback {
            return start_builtin_demo(shell).map_err(DesktopError::DemoLaunch);
        }
        Ok(())
    }

    /// Builds the trusted Rune shell over this composition's runtime handle
    /// with the composed host launcher entries.
    ///
    /// # Errors
    ///
    /// Returns [`BridgeStartError`] when the background bridge command thread
    /// cannot be spawned.
    pub fn build_shell(&self) -> Result<RuneShell, BridgeStartError> {
        RuneShell::new(
            self.runtime_handle(),
            self.shell_config.clone(),
            BridgeConfig::default(),
        )
    }
}

/// Composes the desktop package catalog, profile, model provider and runtime
/// without opening a window.
///
/// The function discovers repository packages from the configured package
/// roots, feeds every discovered manifest [`ConfigSchema`](freya_runtime::ConfigSchema)
/// into [`AppConfigSchemas`], loads the optional profile document from
/// [`DesktopConfig::profile_path`], resolves the active profile layered over
/// [`DesktopConfig::profile_defaults`] into a [`ResolvedProfile`], assembles
/// every discovered app bundle, composes the host launcher configuration and
/// maps the resolved provider/model selection through the composition root's
/// [`ProviderCatalog`] into a [`Runtime`]. With no resolved model selection it
/// keeps the explicit [`Runtime::without_provider`] fallback.
///
/// Package discovery and binding execute no package code, profile values never
/// grant capabilities and manifest capability declarations remain requests. A
/// configured default app must match a discovered launchable `app` bundle; an
/// unknown, non-app or broken default app fails startup instead of falling
/// back. With no packaged app discovered and no configured default app, the
/// embedded built-in demo fallback remains active.
///
/// # Errors
///
/// Returns [`DesktopError::PackageDiscovery`] when a package root is invalid
/// or package discovery/validation fails, [`DesktopError::PackageBundle`]
/// when a discovered app bundle has a broken dependency graph,
/// [`DesktopError::DefaultApp`] when the resolved default app is unknown,
/// non-launchable or has no bundle, [`DesktopError::ProfileLoad`] when a
/// configured profile document is missing, unreadable, oversized, malformed or
/// an unsupported schema version, [`DesktopError::ProfileResolve`] when
/// resolution fails or app settings violate a discovered manifest schema,
/// [`DesktopError::ProviderCatalog`] when the built-in catalog cannot be built,
/// [`DesktopError::ProviderSelection`] when the resolved selection cannot be
/// mapped, and [`DesktopError::ProviderResolution`] when no registered adapter
/// serves the selected provider or model. Provider failures never silently fall
/// back to the provider-less runtime or the scripted provider.
pub fn compose_desktop(config: &DesktopConfig) -> Result<DesktopComposition, DesktopError> {
    let package_roots = resolve_desktop_package_roots(config)?;
    let packages = discover_packages(&package_roots).map_err(DesktopError::PackageDiscovery)?;
    let schemas = desktop_config_schemas(&packages)?;
    let resolved_profile = resolve_desktop_profile(config, &schemas)?;
    let bundles = packages
        .app_bundles()
        .map_err(DesktopError::PackageBundle)?;
    let default_app_bundle = resolve_default_bundle(&packages, &bundles, &resolved_profile)?;
    let builtin_demo_fallback = bundles.is_empty();
    let shell_config = if builtin_demo_fallback {
        builtin_shell_config()
    } else {
        packaged_shell_config(&bundles)
    };
    let (runtime, provider) = match resolve_desktop_provider(&resolved_profile)? {
        Some((configured, provider)) => (Runtime::new(configured.into_provider()), Some(provider)),
        None => (Runtime::without_provider(), None),
    };
    Ok(DesktopComposition {
        runtime,
        resolved_profile,
        provider,
        packages,
        bundles,
        default_app_bundle,
        shell_config,
        builtin_demo_fallback,
    })
}

fn resolve_desktop_package_roots(config: &DesktopConfig) -> Result<Vec<PathBuf>, DesktopError> {
    if let Some(roots) = config.package_roots() {
        return Ok(roots.to_vec());
    }
    let current = std::env::current_dir().map_err(|error| {
        DesktopError::PackageDiscovery(RuntimeError::new(
            RuntimeErrorCode::PackageRootInvalid,
            format!("cannot determine the current directory for default package roots: {error}"),
        ))
    })?;
    let executable = std::env::current_exe().ok();
    resolve_default_package_roots(&current, executable.as_deref())
        .map_err(DesktopError::PackageDiscovery)
}

fn resolve_default_package_roots(
    current: &Path,
    executable: Option<&Path>,
) -> Result<Vec<PathBuf>, RuntimeError> {
    let mut bases = vec![current.to_path_buf()];
    if let Some(executable) = executable {
        for base in executable_package_root_bases(executable) {
            if !bases.contains(&base) {
                bases.push(base);
            }
        }
    }
    let mut fallback = None;
    for base in bases {
        let roots = existing_repository_package_roots(&base);
        if roots.is_empty() {
            continue;
        }
        let packages = discover_packages(&roots)?;
        let has_launchable_app = packages
            .packages()
            .iter()
            .any(|package| package.kind() == PackageKind::App)
            && packages
                .app_bundles()
                .is_ok_and(|bundles| !bundles.is_empty());
        if has_launchable_app {
            return Ok(roots);
        }
        if fallback.is_none() {
            fallback = Some(roots);
        }
    }
    Ok(fallback.unwrap_or_default())
}

fn executable_package_root_bases(executable: &Path) -> Vec<PathBuf> {
    let Some(directory) = executable.parent() else {
        return Vec::new();
    };
    if directory.as_os_str().is_empty() {
        return Vec::new();
    }
    let mut bases = vec![directory.to_path_buf()];
    // A macOS app bundle places the executable in `Contents/MacOS` and packaged
    // package roots in its sibling `Contents/Resources` directory.
    if directory.file_name().and_then(|name| name.to_str()) == Some("MacOS") {
        if let Some(contents) = directory.parent() {
            bases.push(contents.join("Resources"));
        }
    }
    bases
}

fn existing_repository_package_roots(base: &Path) -> Vec<PathBuf> {
    repository_package_roots(base)
        .into_iter()
        .filter(|root| {
            fs::symlink_metadata(root)
                .map(|metadata| metadata.file_type().is_dir())
                .unwrap_or(false)
        })
        .collect()
}

fn desktop_config_schemas(packages: &DiscoveredPackages) -> Result<AppConfigSchemas, DesktopError> {
    let mut schemas = AppConfigSchemas::new();
    for package in packages.packages() {
        schemas
            .insert(package.id().clone(), package.manifest().config().clone())
            .map_err(DesktopError::PackageDiscovery)?;
    }
    Ok(schemas)
}

fn resolve_desktop_profile(
    config: &DesktopConfig,
    schemas: &AppConfigSchemas,
) -> Result<ResolvedProfile, DesktopError> {
    let store = match config.profile_path() {
        Some(path) => ProfileFileAdapter::new(path)
            .load()
            .map_err(DesktopError::ProfileLoad)?,
        None => ProfileStore::new(),
    };
    store
        .resolve_active(config.profile_defaults(), schemas)
        .map_err(DesktopError::ProfileResolve)
}

fn resolve_default_bundle(
    packages: &DiscoveredPackages,
    bundles: &[AppBundle],
    resolved_profile: &ResolvedProfile,
) -> Result<Option<AppBundle>, DesktopError> {
    let Some(app_id) = resolved_profile.default_app() else {
        return Ok(None);
    };
    let Some(package) = packages.get(app_id) else {
        return Err(DesktopError::DefaultApp(RuntimeError::new(
            RuntimeErrorCode::PackageNotFound,
            format!(
                "the configured default app package `{app_id}` is not among the discovered packages"
            ),
        )));
    };
    if package.kind() != PackageKind::App {
        return Err(DesktopError::DefaultApp(RuntimeError::new(
            RuntimeErrorCode::PackageNotLaunchable,
            format!(
                "the configured default app package `{app_id}` has kind `{}`; only `app` packages are launchable",
                package.kind()
            ),
        )));
    }
    match bundles.iter().find(|bundle| bundle.app_id() == app_id) {
        Some(bundle) => Ok(Some(bundle.clone())),
        None => Err(DesktopError::DefaultApp(RuntimeError::new(
            RuntimeErrorCode::PackageBundleInvalid,
            format!("the configured default app package `{app_id}` has no assembled app bundle"),
        ))),
    }
}

fn packaged_shell_config(bundles: &[AppBundle]) -> ShellConfig {
    let mut config = ShellConfig::new("Freya", (1024.0, 680.0));
    for bundle in bundles {
        config = config.with_app(
            ShellApp::new(bundle.launcher_title(), bundle.app_package().clone())
                .with_plugins(bundle.plugin_packages()),
        );
    }
    config
}

fn resolve_desktop_provider(
    resolved_profile: &ResolvedProfile,
) -> Result<Option<(ConfiguredProvider, DesktopProviderBinding)>, DesktopError> {
    let Some(model) = resolved_profile.model() else {
        return Ok(None);
    };
    let (provider_id, model_id) = model.as_provider_model();
    let selection = ProviderSelection::new(provider_id, model_id).map_err(|error| {
        DesktopError::ProviderSelection {
            provider: provider_id.to_owned(),
            model: model_id.to_owned(),
            source: Box::new(error),
        }
    })?;
    let catalog = desktop_provider_catalog()?;
    let configured = catalog
        .resolve(&ProviderConfig::new(selection))
        .map_err(|error| DesktopError::ProviderResolution {
            provider: provider_id.to_owned(),
            model: model_id.to_owned(),
            source: Box::new(error),
        })?;
    let binding = DesktopProviderBinding {
        provider_id: configured.provider_id().to_owned(),
        model: configured.model().as_str().to_owned(),
    };
    Ok(Some((configured, binding)))
}

fn desktop_provider_catalog() -> Result<ProviderCatalog, DesktopError> {
    let generator =
        ScriptedGenerator::with_text(SCRIPTED_PROVIDER_MODEL_REF, SCRIPTED_PROVIDER_TEXT).map_err(
            |error| DesktopError::ProviderCatalog {
                source: Box::new(error),
            },
        )?;
    let adapter = ScriptedProviderAdapter::from_scripted(SCRIPTED_PROVIDER_VENDOR, generator)
        .map_err(|error| DesktopError::ProviderCatalog {
            source: Box::new(error),
        })?;
    let mut catalog = ProviderCatalog::new();
    catalog
        .register(SCRIPTED_PROVIDER_ID, Arc::new(adapter))
        .map_err(|error| DesktopError::ProviderCatalog {
            source: Box::new(error),
        })?;
    Ok(catalog)
}

/// Why the `freya` desktop executable failed to start or stopped unexpectedly.
#[derive(Debug)]
pub enum DesktopError {
    /// The trusted shell or its background runtime bridge could not start.
    ShellStart(BridgeStartError),
    /// The built-in demo app launch command could not be submitted.
    DemoLaunch(BridgeSubmitError),
    /// The configured default app bundle launch command could not be submitted.
    DefaultAppLaunch(BridgeSubmitError),
    /// The Rune desktop event loop failed to start or run.
    EventLoop(String),
    /// Repository package discovery or manifest binding failed.
    PackageDiscovery(RuntimeError),
    /// Assembling discovered app bundles failed.
    PackageBundle(RuntimeError),
    /// The resolved profile default app is unknown, non-launchable or has no
    /// assembled bundle.
    DefaultApp(RuntimeError),
    /// An explicitly configured `profile/v1` profile document could not be
    /// loaded or decoded.
    ProfileLoad(RuntimeError),
    /// Resolving the active profile layered over the host defaults failed.
    ProfileResolve(RuntimeError),
    /// The resolved profile model selection could not be mapped into a host
    /// provider selection.
    ProviderSelection {
        /// Provider id named by the resolved profile.
        provider: String,
        /// Vendor model string named by the resolved profile.
        model: String,
        /// Structured selection failure source.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// No registered provider adapter could resolve the configured selection.
    ProviderResolution {
        /// Provider id named by the resolved profile.
        provider: String,
        /// Vendor model string named by the resolved profile.
        model: String,
        /// Structured provider catalog resolution failure source.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The composition root could not build its provider catalog.
    ProviderCatalog {
        /// Structured provider catalog setup failure source.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl DesktopError {
    /// Returns the stable process exit code for this failure.
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::ShellStart(_)
            | Self::DemoLaunch(_)
            | Self::DefaultAppLaunch(_)
            | Self::PackageDiscovery(_)
            | Self::PackageBundle(_)
            | Self::DefaultApp(_)
            | Self::ProfileLoad(_)
            | Self::ProfileResolve(_)
            | Self::ProviderSelection { .. }
            | Self::ProviderResolution { .. }
            | Self::ProviderCatalog { .. } => EXIT_CODE_STARTUP_FAILURE,
            Self::EventLoop(_) => EXIT_CODE_EVENT_LOOP_FAILURE,
        }
    }

    /// Returns a stable diagnostic code for this failure.
    ///
    /// Package discovery, bundle assembly, default-app and profile load/resolve
    /// failures keep the stable runtime `PACKAGE_*`, `MANIFEST_*`, `PROFILE_*`
    /// or `BUNDLE`-related code from [`RuntimeError::code`]; shell, launch,
    /// event-loop, provider selection, provider resolution and provider catalog
    /// failures return stable desktop codes instead.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ShellStart(_) => "SHELL_START_FAILED",
            Self::DemoLaunch(_) => "DEMO_LAUNCH_FAILED",
            Self::DefaultAppLaunch(_) => "DEFAULT_APP_LAUNCH_FAILED",
            Self::EventLoop(_) => "EVENT_LOOP_FAILED",
            Self::PackageDiscovery(error)
            | Self::PackageBundle(error)
            | Self::DefaultApp(error)
            | Self::ProfileLoad(error)
            | Self::ProfileResolve(error) => error.code().as_str(),
            Self::ProviderSelection { .. } => "PROVIDER_SELECTION_INVALID",
            Self::ProviderResolution { .. } => "PROVIDER_RESOLUTION_FAILED",
            Self::ProviderCatalog { .. } => "PROVIDER_CATALOG_FAILED",
        }
    }
}

impl fmt::Display for DesktopError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShellStart(error) => {
                write!(formatter, "failed to start the desktop shell: {error}")
            }
            Self::DemoLaunch(error) => {
                write!(formatter, "failed to launch the built-in demo app: {error}")
            }
            Self::DefaultAppLaunch(error) => {
                write!(formatter, "failed to launch the configured default app: {error}")
            }
            Self::EventLoop(message) => {
                write!(formatter, "the Rune desktop event loop failed: {message}")
            }
            Self::PackageDiscovery(error) => {
                write!(formatter, "package discovery failed: {error}")
            }
            Self::PackageBundle(error) => {
                write!(formatter, "app bundle assembly failed: {error}")
            }
            Self::DefaultApp(error) => {
                write!(formatter, "the configured default app is invalid: {error}")
            }
            Self::ProfileLoad(error) => {
                write!(formatter, "failed to load the desktop profile: {error}")
            }
            Self::ProfileResolve(error) => {
                write!(formatter, "failed to resolve the desktop profile: {error}")
            }
            Self::ProviderSelection {
                provider,
                model,
                source,
            } => write!(
                formatter,
                "the configured provider selection {provider:?}/{model:?} is invalid: {source}"
            ),
            Self::ProviderResolution {
                provider,
                model,
                source,
            } => write!(
                formatter,
                "failed to resolve the configured model provider {provider:?} for model {model:?}: {source}"
            ),
            Self::ProviderCatalog { source } => {
                write!(formatter, "failed to build the desktop provider catalog: {source}")
            }
        }
    }
}

impl std::error::Error for DesktopError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ShellStart(error) => Some(error),
            Self::DemoLaunch(error) => Some(error),
            Self::DefaultAppLaunch(error) => Some(error),
            Self::EventLoop(_) => None,
            Self::PackageDiscovery(error)
            | Self::PackageBundle(error)
            | Self::DefaultApp(error)
            | Self::ProfileLoad(error)
            | Self::ProfileResolve(error) => Some(error),
            Self::ProviderSelection { source, .. }
            | Self::ProviderResolution { source, .. }
            | Self::ProviderCatalog { source } => Some(source.as_ref()),
        }
    }
}

/// Runs the `freya` desktop executable until its window quits.
///
/// Startup composes repository packages, profile, configured provider and
/// runtime through [`compose_desktop`] with [`DesktopConfig::from_env`], so
/// [`PACKAGE_ROOTS_ENV`] selects explicit package roots and
/// [`PROFILE_PATH_ENV`] selects an optional `profile/v1` document. A profile
/// with no default app resolves defaults alone; no model selection falls back
/// to the provider-less runtime. The composition stays alive for the whole
/// event loop; the shell owns the background bridge and Rune window;
/// [`DesktopComposition::start_default_app`] submits the resolved default app
/// bundle launch, or the built-in demo fallback launch when no packaged app is
/// discovered, through the bounded bridge command queue before the event loop
/// begins. After the event loop returns (on quit or window failure), the bridge
/// is shut down explicitly to join its command thread before the runtime drops
/// its host executor.
///
/// # Errors
///
/// Returns a [`DesktopError`] when package discovery or bundle assembly fails,
/// the resolved default app is unknown or non-launchable, profile or provider
/// composition fails, the shell cannot start, the startup launch cannot be
/// submitted, or the Rune event loop fails. A normal window close or quit
/// returns `Ok(())`.
pub fn run_desktop() -> Result<(), DesktopError> {
    let config = DesktopConfig::from_env();
    let composition = compose_desktop(&config)?;
    let shell = composition
        .build_shell()
        .map_err(DesktopError::ShellStart)?;
    composition.start_default_app(&shell)?;
    let controller = shell.controller();
    let result = shell.into_app().try_run().map_err(DesktopError::EventLoop);
    controller.shutdown();
    drop(composition);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use freya_runtime::RuntimeErrorCode;

    #[test]
    fn the_builtin_demo_package_is_explicit_and_wired_into_the_launcher() {
        let package = builtin_demo_package();
        assert_eq!(package.id().as_str(), BUILTIN_DEMO_APP_ID);
        assert_eq!(package.version().as_str(), "1.0.0");
        let config = builtin_shell_config();
        assert_eq!(config.title(), "Freya");
        assert_eq!(config.apps().len(), 1);
        assert_eq!(config.apps()[0].title(), BUILTIN_DEMO_APP_TITLE);
        assert_eq!(config.apps()[0].package_id(), BUILTIN_DEMO_APP_ID);
        assert!(config.apps()[0].plugins().is_empty());
    }

    #[test]
    fn the_builtin_scripted_provider_constants_are_consistent() {
        assert_eq!(
            format!("{SCRIPTED_PROVIDER_VENDOR}/{SCRIPTED_PROVIDER_MODEL}"),
            SCRIPTED_PROVIDER_MODEL_REF
        );
        assert!(SCRIPTED_PROVIDER_ID.contains("scripted"));
        assert!(!SCRIPTED_PROVIDER_TEXT.is_empty());
    }

    #[test]
    fn desktop_configuration_uses_the_documented_profile_path_and_package_roots_env_conventions() {
        let config = DesktopConfig::default();
        assert_eq!(config.profile_path(), None);
        assert_eq!(config.profile_defaults(), &ProfileDefaults::new());
        assert_eq!(config.package_roots(), None);
        assert_eq!(profile_path_from_env(None), None);
        assert_eq!(profile_path_from_env(Some(OsString::from(""))), None);
        assert_eq!(
            profile_path_from_env(Some(OsString::from("profiles.json"))),
            Some(PathBuf::from("profiles.json"))
        );
        assert_eq!(package_roots_from_env(None), None);
        assert_eq!(package_roots_from_env(Some(OsString::from(""))), None);
        let joined = std::env::join_paths([PathBuf::from("bundles"), PathBuf::from("plugins")]);
        let joined = match joined {
            Ok(value) => value,
            Err(error) => panic!("join package root paths: {error}"),
        };
        assert_eq!(
            package_roots_from_env(Some(joined)),
            Some(vec![PathBuf::from("bundles"), PathBuf::from("plugins")])
        );
        let single = DesktopConfig::new().with_package_root("first");
        assert_eq!(
            single.package_roots(),
            Some([PathBuf::from("first")].as_slice())
        );
        let configured = DesktopConfig::new().with_package_roots(["second", "third"]);
        assert_eq!(
            configured.package_roots(),
            Some([PathBuf::from("second"), PathBuf::from("third")].as_slice())
        );
    }

    #[test]
    fn default_repository_package_roots_include_only_existing_roots_in_repository_order() {
        let counter = std::sync::atomic::AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "freya-rune-default-package-roots-{}-{}",
            std::process::id(),
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        if let Err(error) = fs::create_dir_all(path.join("skills")) {
            panic!("create skills root: {error}");
        }
        if let Err(error) = fs::create_dir_all(path.join("bundles")) {
            panic!("create bundles root: {error}");
        }
        let roots = existing_repository_package_roots(&path);
        assert_eq!(
            roots,
            vec![path.join("bundles"), path.join("skills")],
            "existing default package roots must follow repository root order"
        );
        let _removed = fs::remove_dir_all(&path);
    }

    #[test]
    fn default_package_roots_skip_partial_non_app_current_roots_and_prefer_executable_app_roots() {
        let base = unique_test_directory("fallback");
        let current = base.join("current");
        let executable_dir = base.join("archive");
        let executable = executable_dir.join("freya");
        write_test_plugin_package(&current.join("plugins"), "partial-plugin", "partial.plugin");
        write_test_app_package(
            &executable_dir.join("bundles"),
            "packaged-app",
            "fallback.app",
        );
        if let Err(error) = fs::create_dir_all(executable_dir.join("skills")) {
            panic!("create executable skills root: {error}");
        }

        let from_current = expect_roots(resolve_default_package_roots(&current, Some(&executable)));
        assert_eq!(
            from_current,
            vec![
                executable_dir.join("bundles"),
                executable_dir.join("skills")
            ],
            "a partial current-directory root without a launchable app must fall back to executable-adjacent roots"
        );

        let partial_only = expect_roots(resolve_default_package_roots(&current, None));
        assert_eq!(
            partial_only,
            vec![current.join("plugins")],
            "valid partial roots are retained when no candidate has a launchable app"
        );
        let app_current = base.join("app-current");
        write_test_app_package(&app_current.join("bundles"), "packaged-app", "current.app");
        let from_app_current = expect_roots(resolve_default_package_roots(
            &app_current,
            Some(&executable),
        ));
        assert_eq!(
            from_app_current,
            vec![app_current.join("bundles")],
            "a current-directory root with a launchable app keeps precedence over executable-adjacent roots"
        );

        let empty_current = base.join("empty");
        if let Err(error) = fs::create_dir_all(&empty_current) {
            panic!("create empty current directory: {error}");
        }
        let from_executable = expect_roots(resolve_default_package_roots(
            &empty_current,
            Some(&executable),
        ));
        assert_eq!(
            from_executable,
            vec![
                executable_dir.join("bundles"),
                executable_dir.join("skills")
            ],
            "the executable directory provides fallback package roots"
        );
        let _removed = fs::remove_dir_all(&base);
    }

    #[test]
    fn default_repository_package_roots_skip_non_directory_entries() {
        let path = unique_test_directory("non-directory");
        if let Err(error) = fs::write(path.join("bundles"), "not a directory") {
            panic!("create non-directory bundles entry: {error}");
        }
        if let Err(error) = fs::create_dir_all(path.join("plugins")) {
            panic!("create plugins root: {error}");
        }
        if let Err(error) = fs::write(path.join("skills"), "not a directory") {
            panic!("create non-directory skills entry: {error}");
        }
        let roots = existing_repository_package_roots(&path);
        assert_eq!(roots, vec![path.join("plugins")]);
        let _removed = fs::remove_dir_all(&path);
    }

    #[test]
    fn default_package_roots_fall_back_to_macos_app_resources_when_executable_is_in_contents_macos()
    {
        let base = unique_test_directory("macos-resources");
        let current = base.join("current");
        let contents = base.join("Freya.app").join("Contents");
        let executable_dir = contents.join("MacOS");
        let resources = contents.join("Resources");
        let executable = executable_dir.join("freya");
        if let Err(error) = fs::create_dir_all(&current) {
            panic!("create current directory: {error}");
        }
        if let Err(error) = fs::create_dir_all(executable_dir) {
            panic!("create MacOS executable directory: {error}");
        }
        for root in ["bundles", "plugins", "skills"] {
            if let Err(error) = fs::create_dir_all(resources.join(root)) {
                panic!("create resources root: {error}");
            }
        }
        write_test_app_package(&resources.join("bundles"), "packaged-app", "macos.app");
        let roots = expect_roots(resolve_default_package_roots(&current, Some(&executable)));
        assert_eq!(
            roots,
            vec![
                resources.join("bundles"),
                resources.join("plugins"),
                resources.join("skills")
            ],
            "a macOS app bundle finds packaged roots under Contents/Resources"
        );
        let _removed = fs::remove_dir_all(&base);
    }

    #[test]
    fn default_package_roots_are_empty_when_neither_current_directory_nor_executable_has_roots() {
        let base = unique_test_directory("none");
        let current = base.join("current");
        let executable = base.join("release").join("freya");
        if let Err(error) = fs::create_dir_all(&current) {
            panic!("create current directory: {error}");
        }
        assert!(
            expect_roots(resolve_default_package_roots(&current, Some(&executable))).is_empty()
        );
        assert!(expect_roots(resolve_default_package_roots(&current, None)).is_empty());
        let _removed = fs::remove_dir_all(&base);
    }

    #[test]
    fn default_package_roots_propagate_discovery_errors_from_malformed_default_packages() {
        let base = unique_test_directory("malformed-default");
        let current = base.join("current");
        write_test_app_package(&current.join("bundles"), "broken-app", "broken.app");
        if let Err(error) = fs::write(
            current.join("bundles").join("broken-app").join("app.toml"),
            "id = \"broken\"\nunterminated = [",
        ) {
            panic!("corrupt test manifest: {error}");
        }
        let error = match resolve_default_package_roots(&current, None) {
            Ok(_) => panic!("malformed default package must fail discovery"),
            Err(error) => error,
        };
        assert_eq!(error.code(), RuntimeErrorCode::ManifestInvalid);
        let _removed = fs::remove_dir_all(&base);
    }

    fn expect_roots(result: Result<Vec<PathBuf>, RuntimeError>) -> Vec<PathBuf> {
        match result {
            Ok(roots) => roots,
            Err(error) => panic!("resolve default package roots failed: {error}"),
        }
    }

    fn unique_test_directory(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let counter = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "freya-rune-desktop-roots-{label}-{}-{counter}",
            std::process::id()
        ));
        if let Err(error) = fs::create_dir_all(&path) {
            panic!("create test directory: {error}");
        }
        path
    }

    fn write_test_app_package(root: &Path, directory: &str, id: &str) {
        let package = root.join(directory);
        if let Err(error) = fs::create_dir_all(package.join("host")) {
            panic!("create test app package: {error}");
        }
        let manifest = format!(
            "schema = \"manifest/v1\"\nid = \"{id}\"\nkind = \"app\"\nversion = \"1.0.0\"\napi_version = 1\nengine = \"lua5.4\"\nentry = \"host/init.lua\"\nui = \"ui/v1\"\nui_slots = [\"main\"]\n\n[metadata]\ntitle = \"Test App\"\n"
        );
        if let Err(error) = fs::write(package.join("app.toml"), manifest) {
            panic!("write test app manifest: {error}");
        }
        if let Err(error) = fs::write(
            package.join("host").join("init.lua"),
            "local M = {}\nreturn M\n",
        ) {
            panic!("write test app entry: {error}");
        }
    }

    fn write_test_plugin_package(root: &Path, directory: &str, id: &str) {
        let package = root.join(directory);
        if let Err(error) = fs::create_dir_all(package.join("host")) {
            panic!("create test plugin package: {error}");
        }
        let manifest = format!(
            "schema = \"manifest/v1\"\nid = \"{id}\"\nkind = \"plugin\"\nversion = \"0.1.0\"\napi_version = 1\nengine = \"lua5.4\"\nentry = \"host/init.lua\"\nprovide = [\"test.service\"]\n\n[metadata]\ntitle = \"Test Plugin\"\n"
        );
        if let Err(error) = fs::write(package.join("app.toml"), manifest) {
            panic!("write test plugin manifest: {error}");
        }
        if let Err(error) = fs::write(
            package.join("host").join("init.lua"),
            "local M = {}\nreturn M\n",
        ) {
            panic!("write test plugin entry: {error}");
        }
    }

    #[test]
    fn desktop_errors_expose_stable_exit_codes_and_diagnostics() {
        let event_loop = DesktopError::EventLoop("display unavailable".to_owned());
        assert_eq!(event_loop.exit_code(), EXIT_CODE_EVENT_LOOP_FAILURE);
        assert_eq!(event_loop.code(), "EVENT_LOOP_FAILED");
        assert_eq!(EXIT_CODE_EVENT_LOOP_FAILURE, 2);
        assert_eq!(EXIT_CODE_STARTUP_FAILURE, 1);
        assert_eq!(
            event_loop.to_string(),
            "the Rune desktop event loop failed: display unavailable"
        );
        assert!(std::error::Error::source(&event_loop).is_none());
        assert!(!format!("{event_loop:?}").is_empty());

        let launch = DesktopError::DemoLaunch(crate::BridgeSubmitError::Closed);
        assert_eq!(launch.exit_code(), EXIT_CODE_STARTUP_FAILURE);
        assert_eq!(launch.code(), "DEMO_LAUNCH_FAILED");
        assert_eq!(
            launch.to_string(),
            "failed to launch the built-in demo app: the runtime bridge is closed"
        );
        assert!(std::error::Error::source(&launch).is_some());

        let package_discovery = DesktopError::PackageDiscovery(RuntimeError::new(
            RuntimeErrorCode::PackageRootInvalid,
            "missing root",
        ));
        assert_eq!(package_discovery.exit_code(), EXIT_CODE_STARTUP_FAILURE);
        assert_eq!(package_discovery.code(), "PACKAGE_ROOT_INVALID");
        assert!(package_discovery.to_string().contains("package discovery"));
        assert!(std::error::Error::source(&package_discovery).is_some());

        let default_app = DesktopError::DefaultApp(RuntimeError::new(
            RuntimeErrorCode::PackageNotFound,
            "missing app",
        ));
        assert_eq!(default_app.code(), "PACKAGE_NOT_FOUND");
        assert!(default_app.to_string().contains("default app"));

        let default_launch = DesktopError::DefaultAppLaunch(crate::BridgeSubmitError::Closed);
        assert_eq!(default_launch.exit_code(), EXIT_CODE_STARTUP_FAILURE);
        assert_eq!(default_launch.code(), "DEFAULT_APP_LAUNCH_FAILED");
        assert!(std::error::Error::source(&default_launch).is_some());

        let selection = DesktopError::ProviderSelection {
            provider: "bad".to_owned(),
            model: "model".to_owned(),
            source: Box::new(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                "invalid selection",
            )),
        };
        assert_eq!(selection.exit_code(), EXIT_CODE_STARTUP_FAILURE);
        assert_eq!(selection.code(), "PROVIDER_SELECTION_INVALID");
        assert!(selection.to_string().contains("bad"));
        assert!(std::error::Error::source(&selection).is_some());
    }
}
