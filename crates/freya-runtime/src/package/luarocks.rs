//! Host-owned LuaRocks-compatible external package adapter.
//!
//! Freya does not bundle a LuaRocks client, registry, network transport,
//! `.rockspec` Lua-table parser, native C-module loader or bytecode loader.
//! Instead [`LuaRocksAdapter`] composes a [`PackageStore`] with an explicit,
//! replaceable host seam: a host composition may inject a [`LuaRocksRunner`]
//! backed by an approved local tool or process capability (for example an
//! allowlisted process call through `freya-capabilities`). The runtime ships no
//! default runner: [`LuaRocksAdapter::unconfigured`] and
//! [`LuaRocksAdapter::default`] fail closed with
//! [`RuntimeErrorCode::LuaRocksUnavailable`] before acquiring the store lock or
//! creating any staging directory.
//!
//! A runner materializes a bounded, normalized LuaRocks staging tree into an
//! empty hidden staging directory supplied by the runtime:
//!
//! ```text
//! <staging>/
//!   |-- app.toml          # closed manifest/v1 identity, kind, version and entry
//!   |-- host/
//!   |     `-- init.lua    # confined package entry source
//!   `-- lua/
//!         `-- <module>.lua  # pure-Lua rock modules; nested directories allowed
//! ```
//!
//! The runtime never parses `.rockspec` Lua tables or constructs remote URLs;
//! the host runner owns resolving approved local sources and translating rock
//! metadata into the `manifest/v1` envelope. The adapter then validates and
//! maps the staging tree fail-closed: only regular UTF-8 `app.toml`,
//! `host/init.lua` and `.lua` module files are accepted, symlinks, hidden
//! entries, native artifacts (`lib/`, `src/`, `.so`, `.dll`, `.dylib`, `.a`,
//! `.o`, `.luac`), rockspecs, bytecode signatures, NUL bytes, path escapes,
//! invalid module names and exceeded file, directory, byte, path or depth
//! limits are rejected with [`RuntimeErrorCode::LuaRocksRejected`]. LuaRocks
//! modules under `lua/` are mapped one-to-one to package-root module paths so
//! their original `require("<module>")` names work through the App Managed
//! package-local module loader, while `app.toml` and `host/init.lua` keep the
//! repository package layout. The mapped tree goes through the same staged
//! validation, duplicate/version policy, atomic commit and rollback path as
//! local directory installs, and uninstall/update work uniformly.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use freya_lua_host::validate_lua_source;

use crate::error::{RuntimeError, RuntimeErrorCode};
use crate::manifest::PackageManifest;

use super::discovery::PACKAGE_MANIFEST_FILE;
use super::install::{
    read_bounded_file, read_directory_sorted, relative_path_text, validate_package_entry_name,
    InstalledPackage, PackageInstallLimits, PackageReplacePolicy, PackageStore,
};

const MAX_REQUEST_PACKAGE_BYTES: usize = 128;
const MAX_REQUEST_VERSION_BYTES: usize = 64;
const LUAROCKS_ENTRY_PATH: &str = "host/init.lua";
const LUAROCKS_HOST_DIRECTORY: &str = "host";
const LUAROCKS_MODULE_DIRECTORY: &str = "lua";

/// Stable classification of a [`LuaRocksRunner`] failure.
///
/// Every variant has an uppercase `LUAROCKS_*` spelling that stays stable for
/// host composition and diagnostics. The runtime maps these codes into
/// [`RuntimeErrorCode`] values and removes staging after any failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LuaRocksErrorCode {
    /// No approved local tool, source or runner backend is available.
    Unavailable,
    /// The request identity was not accepted by the runner.
    InvalidRequest,
    /// The runner rejected the requested package, supported subset or source.
    Rejected,
    /// The configured approved source does not contain the requested package.
    NotFound,
    /// Materialization exceeded its deadline and was terminated.
    Timeout,
    /// Materialization was cancelled before completion.
    Cancelled,
    /// The runner's host authority was revoked or access was denied.
    Revoked,
    /// The runner's bounded output or quota was exceeded.
    OutputLimitExceeded,
    /// The runner encountered a local I/O failure.
    IoFailed,
    /// The runner failed for another structured reason.
    Failed,
}

impl LuaRocksErrorCode {
    /// Returns the stable uppercase spelling used in diagnostics and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "LUAROCKS_UNAVAILABLE",
            Self::InvalidRequest => "LUAROCKS_INVALID_REQUEST",
            Self::Rejected => "LUAROCKS_REJECTED",
            Self::NotFound => "LUAROCKS_NOT_FOUND",
            Self::Timeout => "LUAROCKS_TIMEOUT",
            Self::Cancelled => "LUAROCKS_CANCELLED",
            Self::Revoked => "LUAROCKS_REVOKED",
            Self::OutputLimitExceeded => "LUAROCKS_OUTPUT_LIMIT_EXCEEDED",
            Self::IoFailed => "LUAROCKS_IO_FAILED",
            Self::Failed => "LUAROCKS_FAILED",
        }
    }

    fn runtime_code(self) -> RuntimeErrorCode {
        match self {
            Self::Unavailable => RuntimeErrorCode::LuaRocksUnavailable,
            Self::InvalidRequest | Self::Rejected | Self::NotFound => {
                RuntimeErrorCode::LuaRocksRejected
            }
            Self::Timeout => RuntimeErrorCode::LuaRocksTimeout,
            Self::Cancelled => RuntimeErrorCode::LuaRocksCancelled,
            Self::Revoked => RuntimeErrorCode::LuaRocksRevoked,
            Self::OutputLimitExceeded | Self::IoFailed | Self::Failed => {
                RuntimeErrorCode::LuaRocksFailed
            }
        }
    }
}

impl fmt::Display for LuaRocksErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One structured failure returned by a [`LuaRocksRunner`].
///
/// A message names the failed rule or operation and never carries captured
/// process output or host paths. The runtime maps the code into a stable
/// [`RuntimeErrorCode`] and cleans its staging directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaRocksError {
    code: LuaRocksErrorCode,
    message: String,
}

impl LuaRocksError {
    /// Creates a runner failure with a stable code and diagnostic message.
    pub fn new(code: LuaRocksErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable failure classification.
    pub const fn code(&self) -> LuaRocksErrorCode {
        self.code
    }

    /// Returns the human-readable failure message.
    pub fn message(&self) -> &str {
        &self.message
    }

    pub(super) fn into_runtime_error(self) -> RuntimeError {
        RuntimeError::new(
            self.code.runtime_code(),
            format!(
                "LuaRocks runner failed: [{}] {}",
                self.code.as_str(),
                self.message
            ),
        )
    }
}

impl fmt::Display for LuaRocksError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for LuaRocksError {}

/// Bounded identity of one LuaRocks package request.
///
/// The request carries only a validated LuaRocks package name and optional
/// version token. It never carries a URL, registry address, filesystem path or
/// capability grant: the host-configured runner owns resolving approved local
/// sources and enforcing its own host authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaRocksRequest {
    package: String,
    version: Option<String>,
}

impl LuaRocksRequest {
    /// Creates a request for the named LuaRocks package.
    ///
    /// The package name must be 1 to 128 ASCII bytes of alphanumeric, `_`, `-`
    /// or `.` characters, with non-empty dot-separated segments and no leading
    /// or trailing dot. It is an identity token only; no remote URL is
    /// derived from it.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when the package name is
    /// malformed or out of bounds.
    pub fn new(package: impl Into<String>) -> Result<Self, RuntimeError> {
        let package = package.into();
        validate_rock_package(&package)?;
        Ok(Self {
            package,
            version: None,
        })
    }

    /// Adds an optional LuaRocks version token to the request.
    ///
    /// The version must be 1 to 64 ASCII printable non-whitespace characters.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`] when the version token is
    /// malformed or out of bounds.
    pub fn with_version(mut self, version: impl Into<String>) -> Result<Self, RuntimeError> {
        let version = version.into();
        if version.is_empty()
            || version.len() > MAX_REQUEST_VERSION_BYTES
            || !version.bytes().all(|byte| (0x21..=0x7E).contains(&byte))
        {
            return Err(RuntimeError::new(
                RuntimeErrorCode::InvalidArgument,
                format!(
                    "LuaRocks version must be 1 to {MAX_REQUEST_VERSION_BYTES} printable non-whitespace ASCII characters"
                ),
            ));
        }
        self.version = Some(version);
        Ok(self)
    }

    /// Returns the requested LuaRocks package name.
    pub fn package(&self) -> &str {
        &self.package
    }

    /// Returns the requested LuaRocks version token, if one was specified.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
}

/// Replaceable host seam that materializes one LuaRocks-compatible package
/// tree into runtime-provided staging.
///
/// Freya ships no implementation of this trait and no network client,
/// registry or vendored LuaRocks tool. Host composition owns selecting and
/// approving a local tool or source: a runner may invoke an allowlisted local
/// executable through an approved capability adapter (without bypassing
/// process/path/network policy), copy from a host-approved local rock cache or
/// use an embedded test double. The runner receives an existing empty staging
/// directory inside the target package root and must write the documented
/// normalized tree (`app.toml`, `host/init.lua` and `lua/**/*.lua`), stay
/// inside that directory and return structured [`LuaRocksError`] failures on
/// unavailable
/// tools, timeouts, cancellation, revocation or unsupported packages. The
/// runtime validates every materialized entry fail-closed regardless of runner
/// behavior and never executes package code during installation.
pub trait LuaRocksRunner: Send + Sync {
    /// Materializes the requested LuaRocks package into the empty `staging`
    /// directory.
    ///
    /// # Errors
    ///
    /// Returns structured [`LuaRocksError`] failures for unavailable tools,
    /// rejected or unsupported requests, timeouts, cancellation, revocation
    /// and I/O or output quota failures.
    fn materialize(&self, request: &LuaRocksRequest, staging: &Path) -> Result<(), LuaRocksError>;
}

/// Host-owned LuaRocks installation adapter over a [`PackageStore`].
///
/// An adapter without a configured runner fails closed with
/// [`RuntimeErrorCode::LuaRocksUnavailable`] before touching the store. An
/// adapter configured through [`LuaRocksAdapter::with_runner`] stages runner
/// output, validates and maps the normalized pure-Lua tree, and commits it
/// through the same atomic store path, replace policy and uninstall semantics
/// as local directory installs.
pub struct LuaRocksAdapter {
    runner: Option<Arc<dyn LuaRocksRunner>>,
}

impl LuaRocksAdapter {
    /// Creates an adapter with no configured runner.
    ///
    /// Installation through this adapter fails closed with
    /// [`RuntimeErrorCode::LuaRocksUnavailable`] before any store side effect.
    pub fn unconfigured() -> Self {
        Self { runner: None }
    }

    /// Creates an adapter over a host-approved runner.
    pub fn with_runner(runner: Arc<dyn LuaRocksRunner>) -> Self {
        Self {
            runner: Some(runner),
        }
    }

    /// Returns whether a host runner is configured.
    pub fn is_configured(&self) -> bool {
        self.runner.is_some()
    }

    /// Installs one LuaRocks package with the default
    /// [`PackageReplacePolicy::RejectExisting`] policy.
    ///
    /// # Errors
    ///
    /// Returns the same structured failures as
    /// [`LuaRocksAdapter::install_with_policy`].
    pub fn install(
        &self,
        store: &PackageStore,
        request: &LuaRocksRequest,
    ) -> Result<InstalledPackage, RuntimeError> {
        self.install_with_policy(store, request, PackageReplacePolicy::RejectExisting)
    }

    /// Installs one LuaRocks package under `policy`.
    ///
    /// The adapter requires a configured host runner, invokes it with an empty
    /// hidden staging directory inside the store root, validates and maps the
    /// normalized pure-Lua tree, and commits it atomically through the package
    /// store. Runner failures, rejected trees and commit conflicts remove all
    /// staging and leave any previous installation intact.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::LuaRocksUnavailable`] when no runner is
    /// configured or the runner reports unavailability, the mapped
    /// [`LuaRocksErrorCode`] failures ([`RuntimeErrorCode::LuaRocksRejected`],
    /// [`RuntimeErrorCode::LuaRocksTimeout`], [`RuntimeErrorCode::LuaRocksCancelled`],
    /// [`RuntimeErrorCode::LuaRocksRevoked`], [`RuntimeErrorCode::LuaRocksFailed`]),
    /// and the store installation failures of
    /// [`PackageStore::install_directory_with_policy`].
    pub fn install_with_policy(
        &self,
        store: &PackageStore,
        request: &LuaRocksRequest,
        policy: PackageReplacePolicy,
    ) -> Result<InstalledPackage, RuntimeError> {
        let runner = match &self.runner {
            Some(runner) => runner,
            None => {
                return Err(RuntimeError::new(
                    RuntimeErrorCode::LuaRocksUnavailable,
                    "no host-approved LuaRocks runner is configured; LuaRocks installation fails closed without running an unconfined tool or inventing a remote source",
                ))
            }
        };
        store.install_from_luarocks(request, policy, runner.as_ref())
    }
}

impl Default for LuaRocksAdapter {
    fn default() -> Self {
        Self::unconfigured()
    }
}

struct RawLuaRocksFile {
    relative: PathBuf,
    content: String,
}

struct RawLuaRocksTree {
    files: Vec<RawLuaRocksFile>,
}

pub(super) fn map_luarocks_tree(
    source_root: &Path,
    target_root: &Path,
    limits: &PackageInstallLimits,
) -> Result<(), RuntimeError> {
    let tree = validate_luarocks_tree(source_root, limits)?;
    let mut module_paths = Vec::new();
    for file in &tree.files {
        let relative = &file.relative;
        if relative == Path::new(PACKAGE_MANIFEST_FILE) {
            write_mapped_file(target_root, relative, &file.content)?;
            continue;
        }
        if relative == Path::new(LUAROCKS_ENTRY_PATH) {
            write_mapped_file(target_root, relative, &file.content)?;
            continue;
        }
        let module_relative = require_module_relative(relative)?;
        if module_relative == Path::new(LUAROCKS_ENTRY_PATH)
            || module_relative == Path::new(PACKAGE_MANIFEST_FILE)
        {
            return Err(rocks_rejected(format!(
                "LuaRocks module `{}` maps onto reserved package entry `{}`",
                relative_path_text(relative).unwrap_or_else(|| "<invalid>".to_owned()),
                relative_path_text(&module_relative).unwrap_or_else(|| "<invalid>".to_owned())
            )));
        }
        if module_paths
            .iter()
            .any(|existing: &PathBuf| existing == &module_relative)
        {
            return Err(rocks_rejected(format!(
                "LuaRocks modules map onto the same package module path `{}`",
                relative_path_text(&module_relative).unwrap_or_else(|| "<invalid>".to_owned())
            )));
        }
        module_paths.push(module_relative.clone());
        write_mapped_file(target_root, &module_relative, &file.content)?;
    }
    if module_paths.is_empty() {
        return Err(rocks_rejected(
            "LuaRocks tree must contain at least one pure-Lua module under `lua/`",
        ));
    }
    Ok(())
}

fn validate_luarocks_tree(
    source_root: &Path,
    limits: &PackageInstallLimits,
) -> Result<RawLuaRocksTree, RuntimeError> {
    let metadata = fs::symlink_metadata(source_root).map_err(|error| {
        rocks_failed(format!(
            "LuaRocks staging directory `{}` is unavailable: {error}",
            source_root.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(rocks_rejected(
            "LuaRocks staging root must be a real directory, not a symlink",
        ));
    }
    let mut pending = vec![(PathBuf::new(), 0usize)];
    let mut directories = Vec::new();
    let mut raw_files = Vec::new();
    let mut total_bytes = 0u64;
    let mut manifest_source: Option<String> = None;
    while let Some((relative_dir, depth)) = pending.pop() {
        let absolute_dir = source_root.join(&relative_dir);
        let entries = read_directory_sorted(&absolute_dir, RuntimeErrorCode::LuaRocksRejected)?;
        let mut child_directories = Vec::new();
        for entry in entries {
            let name = entry.file_name().into_string().map_err(|_| {
                rocks_rejected(format!(
                    "LuaRocks tree contains a non-UTF-8 entry name under `{}`",
                    relative_path_text(&relative_dir).unwrap_or_default()
                ))
            })?;
            validate_package_entry_name(&name, RuntimeErrorCode::LuaRocksRejected)?;
            let relative = relative_dir.join(&name);
            let relative_text = relative_path_text(&relative).ok_or_else(|| {
                rocks_rejected(format!(
                    "LuaRocks entry `{}` is not a relative path",
                    relative.display()
                ))
            })?;
            if relative_text.len() > limits.max_path_bytes() {
                return Err(rocks_rejected(format!(
                    "LuaRocks entry `{relative_text}` exceeds the {} byte path limit",
                    limits.max_path_bytes()
                )));
            }
            let entry_path = entry.path();
            let file_type = entry.file_type().map_err(|error| {
                rocks_rejected(format!(
                    "LuaRocks entry `{relative_text}` could not be inspected: {error}"
                ))
            })?;
            if file_type.is_symlink() {
                return Err(rocks_rejected(format!(
                    "LuaRocks tree contains symlink `{relative_text}`; entries must be regular files under staging"
                )));
            }
            if file_type.is_dir() {
                let child_depth = depth.saturating_add(1);
                if child_depth > limits.max_depth() {
                    return Err(rocks_rejected(format!(
                        "LuaRocks entry `{relative_text}` exceeds the maximum depth of {}",
                        limits.max_depth()
                    )));
                }
                if directories.len() >= limits.max_directories() {
                    return Err(rocks_rejected(format!(
                        "LuaRocks tree exceeds the maximum of {} directories",
                        limits.max_directories()
                    )));
                }
                directories.push(relative.clone());
                child_directories.push((relative, child_depth));
                continue;
            }
            if !file_type.is_file() {
                return Err(rocks_rejected(format!(
                    "LuaRocks tree contains unsupported entry `{relative_text}`"
                )));
            }
            if raw_files.len() >= limits.max_files() {
                return Err(rocks_rejected(format!(
                    "LuaRocks tree exceeds the maximum of {} files",
                    limits.max_files()
                )));
            }
            let metadata = fs::symlink_metadata(&entry_path).map_err(|error| {
                rocks_rejected(format!(
                    "LuaRocks entry `{relative_text}` could not be inspected: {error}"
                ))
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(rocks_rejected(format!(
                    "LuaRocks entry `{relative_text}` must be a regular file"
                )));
            }
            if metadata.len() > limits.max_file_bytes() {
                return Err(rocks_rejected(format!(
                    "LuaRocks file `{relative_text}` exceeds the {} byte file limit",
                    limits.max_file_bytes()
                )));
            }
            total_bytes = total_bytes
                .checked_add(metadata.len())
                .ok_or_else(|| rocks_rejected("LuaRocks tree byte total overflowed"))?;
            if total_bytes > limits.max_total_bytes() {
                return Err(rocks_rejected(format!(
                    "LuaRocks tree exceeds the {} byte total limit",
                    limits.max_total_bytes()
                )));
            }
            if relative == Path::new(PACKAGE_MANIFEST_FILE) {
                let bytes = read_bounded_file(
                    &entry_path,
                    limits.max_file_bytes(),
                    RuntimeErrorCode::LuaRocksRejected,
                )?;
                let source = String::from_utf8(bytes).map_err(|_| {
                    rocks_rejected(format!(
                        "LuaRocks manifest `{relative_text}` is not valid UTF-8"
                    ))
                })?;
                manifest_source = Some(source.clone());
                raw_files.push(RawLuaRocksFile {
                    relative,
                    content: source,
                });
                continue;
            }
            if entry_path.extension().and_then(|value| value.to_str()) != Some("lua") {
                return Err(rocks_rejected(format!(
                    "LuaRocks entry `{relative_text}` is not supported; only pure-Lua `.lua` modules, `{PACKAGE_MANIFEST_FILE}` and `{LUAROCKS_ENTRY_PATH}` are accepted (native C modules, bytecode files, rockspecs and archives are rejected)"
                )));
            }
            let bytes = read_bounded_file(
                &entry_path,
                limits.max_file_bytes(),
                RuntimeErrorCode::LuaRocksRejected,
            )?;
            let source = String::from_utf8(bytes).map_err(|_| {
                rocks_rejected(format!(
                    "LuaRocks source `{relative_text}` is not valid UTF-8 text"
                ))
            })?;
            validate_lua_source(&source).map_err(|error| {
                rocks_rejected(format!(
                    "LuaRocks source `{relative_text}` is invalid Lua 5.4 text: {error}"
                ))
            })?;
            raw_files.push(RawLuaRocksFile {
                relative,
                content: source,
            });
        }
        for child in child_directories.into_iter().rev() {
            pending.push(child);
        }
    }
    let manifest_content = match manifest_source {
        Some(content) => content,
        None => {
            return Err(rocks_rejected(format!(
                "LuaRocks tree must contain `{PACKAGE_MANIFEST_FILE}` at its root"
            )))
        }
    };
    let manifest = PackageManifest::parse_str(&manifest_content).map_err(|error| {
        rocks_rejected(format!(
            "LuaRocks manifest `{PACKAGE_MANIFEST_FILE}` failed manifest/v1 parsing: [{}] {}",
            error.code(),
            error.message()
        ))
    })?;
    manifest.validate().map_err(|error| {
        rocks_rejected(format!(
            "LuaRocks manifest `{PACKAGE_MANIFEST_FILE}` failed validation: [{}] {}",
            error.code(),
            error.message()
        ))
    })?;
    if manifest.entry().as_str() != LUAROCKS_ENTRY_PATH {
        return Err(rocks_rejected(format!(
            "LuaRocks manifest entry `{}` must be `{LUAROCKS_ENTRY_PATH}`",
            manifest.entry().as_str()
        )));
    }
    validate_luarocks_layout(&directories, &raw_files)?;
    Ok(RawLuaRocksTree { files: raw_files })
}

fn validate_luarocks_layout(
    directories: &[PathBuf],
    files: &[RawLuaRocksFile],
) -> Result<(), RuntimeError> {
    let mut has_lua_directory = false;
    for directory in directories {
        let text = relative_path_text(directory).ok_or_else(|| {
            rocks_rejected(format!(
                "LuaRocks directory `{}` is not a relative path",
                directory.display()
            ))
        })?;
        if directory == Path::new(LUAROCKS_HOST_DIRECTORY) {
            continue;
        }
        if directory == Path::new(LUAROCKS_MODULE_DIRECTORY) {
            has_lua_directory = true;
            continue;
        }
        if directory.starts_with(LUAROCKS_HOST_DIRECTORY) {
            return Err(rocks_rejected(
                "LuaRocks `host/` may contain only the confined `host/init.lua` entry; nested host directories are not supported",
            ));
        }
        if let Ok(relative_module) = directory.strip_prefix(LUAROCKS_MODULE_DIRECTORY) {
            validate_module_relative_path(relative_module, &text)?;
            continue;
        }
        return Err(rocks_rejected(format!(
            "LuaRocks directory `{text}` is outside the supported `host/` and `lua/` tree layout; native `lib/`, `src/` and other entries are not supported"
        )));
    }
    if !has_lua_directory {
        return Err(rocks_rejected(
            "LuaRocks tree must contain a `lua/` directory with pure-Lua modules",
        ));
    }
    let mut has_entry = false;
    let mut module_count = 0usize;
    for file in files {
        let relative = &file.relative;
        let text = relative_path_text(relative).ok_or_else(|| {
            rocks_rejected(format!(
                "LuaRocks file `{}` is not a relative path",
                relative.display()
            ))
        })?;
        if relative == Path::new(PACKAGE_MANIFEST_FILE) {
            continue;
        }
        if relative == Path::new(LUAROCKS_ENTRY_PATH) {
            has_entry = true;
            continue;
        }
        if relative.starts_with(LUAROCKS_HOST_DIRECTORY) {
            return Err(rocks_rejected(format!(
                "LuaRocks `host/` may contain only `{LUAROCKS_ENTRY_PATH}`; unsupported entry `{text}`"
            )));
        }
        let module_relative = relative
            .strip_prefix(LUAROCKS_MODULE_DIRECTORY)
            .map_err(|_| {
                rocks_rejected(format!(
                    "LuaRocks file `{text}` is outside the supported `lua/` module tree"
                ))
            })?;
        validate_module_file_path(module_relative, &text)?;
        let mapped = require_module_relative(relative)?;
        if mapped == Path::new(LUAROCKS_ENTRY_PATH) {
            return Err(rocks_rejected(format!(
                "LuaRocks module `{text}` collides with the reserved package entry `{LUAROCKS_ENTRY_PATH}`"
            )));
        }
        module_count = module_count.saturating_add(1);
    }
    if !has_entry {
        return Err(rocks_rejected(format!(
            "LuaRocks tree must contain the confined entry `{LUAROCKS_ENTRY_PATH}`"
        )));
    }
    if module_count == 0 {
        return Err(rocks_rejected(
            "LuaRocks tree must contain at least one pure-Lua module under `lua/`",
        ));
    }
    Ok(())
}

fn require_module_relative(relative: &Path) -> Result<PathBuf, RuntimeError> {
    relative
        .strip_prefix(LUAROCKS_MODULE_DIRECTORY)
        .map(Path::to_path_buf)
        .map_err(|_| {
            rocks_rejected(format!(
                "LuaRocks file `{}` is not under `lua/`",
                relative_path_text(relative).unwrap_or_default()
            ))
        })
}

fn validate_module_relative_path(relative: &Path, display: &str) -> Result<(), RuntimeError> {
    for component in relative.components() {
        let segment = match component {
            std::path::Component::Normal(segment) => segment.to_str().ok_or_else(|| {
                rocks_rejected(format!(
                    "LuaRocks module path `{display}` contains a non-UTF-8 segment"
                ))
            })?,
            _ => {
                return Err(rocks_rejected(format!(
                    "LuaRocks module path `{display}` contains an unsupported path segment"
                )))
            }
        };
        if !is_module_segment(segment) {
            return Err(rocks_rejected(format!(
                "LuaRocks module path `{display}` contains segment `{segment}` that is not a valid Lua module name segment"
            )));
        }
    }
    Ok(())
}

fn validate_module_file_path(relative: &Path, display: &str) -> Result<(), RuntimeError> {
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    if !parent.as_os_str().is_empty() {
        validate_module_relative_path(parent, display)?;
    }
    let file_name = relative.file_name().and_then(|value| value.to_str());
    let stem = relative.file_stem().and_then(|value| value.to_str());
    if file_name.is_none()
        || stem.is_none()
        || relative.extension().and_then(|value| value.to_str()) != Some("lua")
    {
        return Err(rocks_rejected(format!(
            "LuaRocks module file `{display}` must use the `.lua` extension"
        )));
    }
    let stem = stem.unwrap_or_default();
    if !is_module_segment(stem) {
        return Err(rocks_rejected(format!(
            "LuaRocks module file `{display}` has a module name segment that is not valid for `require`"
        )));
    }
    Ok(())
}

fn is_module_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn write_mapped_file(
    target_root: &Path,
    relative: &Path,
    content: &str,
) -> Result<(), RuntimeError> {
    let target = target_root.join(relative);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            rocks_failed(format!(
                "cannot create mapped LuaRocks package directory `{}`: {error}",
                parent.display()
            ))
        })?;
    }
    fs::write(&target, content.as_bytes()).map_err(|error| {
        rocks_failed(format!(
            "cannot write mapped LuaRocks package file `{}`: {error}",
            target.display()
        ))
    })
}

fn validate_rock_package(package: &str) -> Result<(), RuntimeError> {
    if package.is_empty() || package.len() > MAX_REQUEST_PACKAGE_BYTES {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            format!("LuaRocks package name must be 1 to {MAX_REQUEST_PACKAGE_BYTES} ASCII bytes"),
        ));
    }
    let valid = !package.starts_with('.')
        && !package.ends_with('.')
        && package.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        });
    if !valid {
        return Err(RuntimeError::new(
            RuntimeErrorCode::InvalidArgument,
            "LuaRocks package name must contain only ASCII letters, digits, `_`, `-` and `.` separators",
        ));
    }
    Ok(())
}

fn rocks_rejected(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::LuaRocksRejected, message)
}

fn rocks_failed(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(RuntimeErrorCode::LuaRocksFailed, message)
}
